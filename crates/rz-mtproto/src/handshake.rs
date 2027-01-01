//! Máquina de estados sans-io do handshake de criação de auth key `MTProto`.
//!
//! Sequência: `req_pq_multi` → `resPQ` → `req_DH_params` →
//! `server_DH_params_ok` → `set_client_DH_params` → `dh_gen_ok`.
//!
//! O transporte e o relógio ficam com o chamador: cada estágio recebe o
//! payload TL da mensagem anterior e devolve o próximo payload a enquadrar
//! como mensagem plaintext (`auth_key_id = 0`).

use rz_tl::{decode_object, encode_object, Object, Value};
use zeroize::Zeroizing;

use subtle::ConstantTimeEq;

use crate::dh::{
    self, compute_auth_key, encrypt_data_with_hash, initial_server_salt, new_nonce_hash,
    validate_dh_prime, validate_dh_public, AuthKey,
};
use crate::error::{MtError, Result};
use crate::rsa_keys::{rsa_pad, select_key};

fn random_bytes<const N: usize>() -> Result<[u8; N]> {
    let mut out = [0u8; N];
    getrandom::fill(&mut out).map_err(|_| MtError::Rng)?;
    Ok(out)
}

/// Resultado final do handshake.
pub struct AuthKeyResult {
    pub auth_key: AuthKey,
    pub server_salt: i64,
    /// `server_time - client_time` no momento do handshake.
    pub time_offset: i64,
    pub dc: i32,
}

/// Resultado intermediário de `handle_dh_gen`.
pub enum DhGenOutcome {
    Done(Box<AuthKeyResult>),
    /// O servidor pediu retry: chamar `retry_payload` e reenviar.
    RetryNeeded,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage {
    Start,
    AwaitingResPq,
    AwaitingServerDh,
    AwaitingDhGen,
    Done,
}

/// Dados do servidor necessários para computar a auth key no fim.
#[derive(Clone)]
struct PendingDh {
    dh_prime: Vec<u8>,
    g_a: Vec<u8>,
    g: i32,
}

/// Estado completo do handshake de auth key.
pub struct Handshake {
    dc: i32,
    nonce: [u8; 16],
    server_nonce: [u8; 16],
    new_nonce: [u8; 32],
    b: Zeroizing<[u8; 256]>,
    retry_id: i64,
    retries: u32,
    time_offset: i64,
    stage: Stage,
    pending_dh: Option<PendingDh>,
    last_auth_key: Option<AuthKey>,
}

impl Handshake {
    /// Inicia um handshake para `dc` com nonces aleatórios.
    pub fn new(dc: i32) -> Result<Self> {
        Self::with_randomness(
            dc,
            random_bytes::<16>()?,
            random_bytes::<32>()?,
            random_bytes::<256>()?,
        )
    }

    /// Construtor injetável para testes determinísticos.
    pub fn with_randomness(
        dc: i32,
        nonce: [u8; 16],
        new_nonce: [u8; 32],
        b: [u8; 256],
    ) -> Result<Self> {
        Ok(Self {
            dc,
            nonce,
            server_nonce: [0u8; 16],
            new_nonce,
            b: Zeroizing::new(b),
            retry_id: 0,
            retries: 0,
            time_offset: 0,
            stage: Stage::Start,
            pending_dh: None,
            last_auth_key: None,
        })
    }

    #[must_use]
    pub fn stage(&self) -> Stage {
        self.stage
    }

    /// Payload TL de `req_pq_multi` para abrir o handshake.
    pub fn start(&mut self) -> Result<Vec<u8>> {
        let schema = rz_tl::schema();
        let bytes = encode_object(&schema, &rz_tl::mtproto::req_pq_multi(self.nonce))?;
        self.stage = Stage::AwaitingResPq;
        Ok(bytes)
    }

    /// Processa `resPQ` e produz `req_DH_params`.
    pub fn handle_res_pq(&mut self, payload: &[u8]) -> Result<Vec<u8>> {
        if self.stage != Stage::AwaitingResPq {
            return Err(MtError::InvalidValue(
                "handshake fora de ordem (resPQ)".into(),
            ));
        }
        let schema = rz_tl::schema();
        let obj = decode_object(&schema, payload)?;
        if obj.name != "resPQ" {
            return Err(MtError::InvalidValue(format!(
                "esperava resPQ, veio {}",
                obj.name
            )));
        }
        check_nonce(&obj, "nonce", &self.nonce)?;
        self.server_nonce = int128(&obj, "server_nonce")?;
        let pq = obj
            .get_bytes("pq")
            .ok_or_else(|| MtError::InvalidValue("resPQ sem pq".into()))?
            .to_vec();
        let fingerprints: Vec<i64> = obj
            .get_vector("server_public_key_fingerprints")
            .map(|v| v.iter().filter_map(Value::as_i64).collect())
            .unwrap_or_default();
        let key = select_key(&fingerprints)?;
        let (p, q) = dh::factor_pq(&pq)?;

        let inner = rz_tl::mtproto::p_q_inner_data_dc(
            &pq,
            &p,
            &q,
            self.nonce,
            self.server_nonce,
            self.new_nonce,
            self.dc,
        );
        let inner_bytes = encode_object(&schema, &inner)?;
        let encrypted = rsa_pad(&inner_bytes, &key)?;

        let req = rz_tl::mtproto::req_dh_params(
            self.nonce,
            self.server_nonce,
            &p,
            &q,
            key.fingerprint,
            &encrypted,
        );
        let bytes = encode_object(&schema, &req)?;
        self.stage = Stage::AwaitingServerDh;
        Ok(bytes)
    }

    /// Processa `server_DH_params_ok` e produz `set_client_DH_params`.
    ///
    /// `client_time` é o unix time local (segundos) usado só para computar
    /// `time_offset` — o relógio pertence ao chamador.
    pub fn handle_server_dh(&mut self, payload: &[u8], client_time: i64) -> Result<Vec<u8>> {
        if self.stage != Stage::AwaitingServerDh {
            return Err(MtError::InvalidValue(
                "handshake fora de ordem (server_DH)".into(),
            ));
        }
        let schema = rz_tl::schema();
        let obj = decode_object(&schema, payload)?;
        if obj.name == "server_DH_params_fail" {
            return Err(MtError::DhRejected("server_DH_params_fail".into()));
        }
        if obj.name != "server_DH_params_ok" {
            return Err(MtError::InvalidValue(format!(
                "esperava server_DH_params_ok, veio {}",
                obj.name
            )));
        }
        check_nonce(&obj, "nonce", &self.nonce)?;
        check_nonce(&obj, "server_nonce", &self.server_nonce)?;
        let encrypted = obj
            .get_bytes("encrypted_answer")
            .ok_or_else(|| MtError::InvalidValue("sem encrypted_answer".into()))?;
        let answer = dh::decrypt_answer_with_hash(encrypted, &self.new_nonce, &self.server_nonce)?;
        let inner = decode_object(&schema, &answer)?;
        if inner.name != "server_DH_inner_data" {
            return Err(MtError::InvalidValue(format!(
                "esperava server_DH_inner_data, veio {}",
                inner.name
            )));
        }
        check_nonce(&inner, "nonce", &self.nonce)?;
        check_nonce(&inner, "server_nonce", &self.server_nonce)?;
        let g = inner
            .get_i32("g")
            .ok_or_else(|| MtError::InvalidValue("sem g".into()))?;
        let dh_prime = inner
            .get_bytes("dh_prime")
            .ok_or_else(|| MtError::InvalidValue("sem dh_prime".into()))?
            .to_vec();
        let g_a = inner
            .get_bytes("g_a")
            .ok_or_else(|| MtError::InvalidValue("sem g_a".into()))?
            .to_vec();
        let server_time = inner
            .get_i32("server_time")
            .ok_or_else(|| MtError::InvalidValue("sem server_time".into()))?;
        validate_dh_prime(g, &dh_prime)?;
        validate_dh_public(&g_a, &dh_prime)?;
        self.time_offset = i64::from(server_time) - client_time;

        let g_bytes = (g as u32).to_be_bytes().to_vec();
        let g_b = dh::dh_modpow(&g_bytes, self.b.as_slice(), &dh_prime)?;
        validate_dh_public(&g_b, &dh_prime)?;
        self.pending_dh = Some(PendingDh { dh_prime, g_a, g });

        let bytes = self.build_set_client_dh_params(&g_b)?;
        self.stage = Stage::AwaitingDhGen;
        Ok(bytes)
    }

    /// Processa `dh_gen_ok`/`dh_gen_retry`/`dh_gen_fail`.
    pub fn handle_dh_gen(&mut self, payload: &[u8]) -> Result<DhGenOutcome> {
        if self.stage != Stage::AwaitingDhGen {
            return Err(MtError::InvalidValue(
                "handshake fora de ordem (dh_gen)".into(),
            ));
        }
        let schema = rz_tl::schema();
        let obj = decode_object(&schema, payload)?;
        check_nonce(&obj, "nonce", &self.nonce)?;
        check_nonce(&obj, "server_nonce", &self.server_nonce)?;
        let pending = self
            .pending_dh
            .as_ref()
            .ok_or_else(|| MtError::InvalidValue("sem DH pendente".into()))?;
        let auth_key = compute_auth_key(&pending.g_a, &self.b, &pending.dh_prime)?;
        // No schema o campo é `int128` (não bytes).
        let hash = ["new_nonce_hash1", "new_nonce_hash2", "new_nonce_hash3"]
            .iter()
            .find_map(|field| match obj.get(field) {
                Some(Value::Int128(v)) => Some(*v),
                _ => None,
            });

        match obj.name.as_str() {
            "dh_gen_ok" => {
                let expected = new_nonce_hash(&self.new_nonce, 1, &auth_key);
                if !hash.is_some_and(|h| bool::from(h.ct_eq(&expected))) {
                    return Err(MtError::DhRejected("new_nonce_hash1 não confere".into()));
                }
                self.stage = Stage::Done;
                Ok(DhGenOutcome::Done(Box::new(AuthKeyResult {
                    server_salt: initial_server_salt(&self.new_nonce, &self.server_nonce),
                    time_offset: self.time_offset,
                    dc: self.dc,
                    auth_key,
                })))
            }
            "dh_gen_retry" => {
                let expected = new_nonce_hash(&self.new_nonce, 2, &auth_key);
                if !hash.is_some_and(|h| bool::from(h.ct_eq(&expected))) {
                    return Err(MtError::DhRejected("new_nonce_hash2 não confere".into()));
                }
                self.retries += 1;
                if self.retries > 3 {
                    return Err(MtError::DhRejected("dh_gen_retry em excesso".into()));
                }
                // retry_id = auth_key_aux_hash da tentativa que falhou; o
                // cliente gera um NOVO b e repete a partir do item 7.
                let aux = dh::auth_key_aux_hash(&auth_key);
                self.retry_id = i64::from_le_bytes(aux);
                self.last_auth_key = Some(auth_key);
                Ok(DhGenOutcome::RetryNeeded)
            }
            "dh_gen_fail" => Err(MtError::DhRejected("dh_gen_fail".into())),
            other => Err(MtError::InvalidValue(format!(
                "esperava dh_gen_*, veio {other}"
            ))),
        }
    }

    /// Regenera `b` e produz o novo `set_client_DH_params` após retry.
    pub fn retry_payload(&mut self) -> Result<Vec<u8>> {
        if self.stage != Stage::AwaitingDhGen {
            return Err(MtError::InvalidValue("retry fora de ordem".into()));
        }
        let pending = self
            .pending_dh
            .as_ref()
            .ok_or_else(|| MtError::InvalidValue("sem DH pendente".into()))?
            .clone();
        loop {
            self.b = Zeroizing::new(random_bytes::<256>()?);
            let g_bytes = (pending.g as u32).to_be_bytes().to_vec();
            let g_b = dh::dh_modpow(&g_bytes, self.b.as_slice(), &pending.dh_prime)?;
            if validate_dh_public(&g_b, &pending.dh_prime).is_ok() {
                return self.build_set_client_dh_params(&g_b);
            }
        }
    }

    fn build_set_client_dh_params(&self, g_b: &[u8]) -> Result<Vec<u8>> {
        let schema = rz_tl::schema();
        let inner =
            rz_tl::mtproto::client_dh_inner_data(self.nonce, self.server_nonce, self.retry_id, g_b);
        let inner_bytes = encode_object(&schema, &inner)?;
        let mut padding = [0u8; 16];
        getrandom::fill(&mut padding).map_err(|_| MtError::Rng)?;
        let encrypted =
            encrypt_data_with_hash(&inner_bytes, &self.new_nonce, &self.server_nonce, &padding)?;
        let req = rz_tl::mtproto::set_client_dh_params(self.nonce, self.server_nonce, &encrypted);
        Ok(encode_object(&schema, &req)?)
    }

    #[cfg(test)]
    pub(crate) fn test_new_nonce(&self) -> &[u8; 32] {
        &self.new_nonce
    }
}

fn check_nonce(obj: &Object, field: &str, expected: &[u8; 16]) -> Result<()> {
    let actual = int128(obj, field)?;
    if &actual != expected {
        return Err(MtError::InvalidValue(format!(
            "nonce {field} não confere no handshake"
        )));
    }
    Ok(())
}

fn int128(obj: &Object, field: &str) -> Result<[u8; 16]> {
    match obj.get(field) {
        Some(Value::Int128(v)) => Ok(*v),
        _ => Err(MtError::InvalidValue(format!("campo {field} ausente"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dh::{
        decrypt_answer_with_hash, dh_modpow, encrypt_data_with_hash, known_dh_prime, new_nonce_hash,
    };
    use crate::rsa_keys::server_public_keys;
    use rz_tl::{decode_object, encode_object, Object, Value};

    /// Simulador do lado do servidor Telegram para o fluxo de auth key.
    struct FakeServer {
        nonce: [u8; 16],
        server_nonce: [u8; 16],
        pq: Vec<u8>,
        server_time: i32,
        a: [u8; 256],
        auth_key: Option<Vec<u8>>,
    }

    impl FakeServer {
        fn new() -> Self {
            let mut a = [0u8; 256];
            a[0] = 0x42;
            a[255] = 0x77;
            Self {
                nonce: [0u8; 16],
                server_nonce: [9u8; 16],
                // 863 * 991 = 855233
                pq: 855_233u64.to_be_bytes().to_vec(),
                server_time: 1_700_000_000,
                a,
                auth_key: None,
            }
        }

        fn res_pq(&mut self, req: &[u8]) -> Vec<u8> {
            let schema = rz_tl::schema();
            let obj = decode_object(&schema, req).unwrap_or_else(|e| panic!("req_pq: {e}"));
            assert_eq!(obj.name, "req_pq_multi");
            if let Some(Value::Int128(n)) = obj.get("nonce") {
                self.nonce = *n;
            }
            let fp = server_public_keys()[0].fingerprint;
            let res = Object::new("resPQ")
                .field("nonce", Value::Int128(self.nonce))
                .field("server_nonce", Value::Int128(self.server_nonce))
                .field("pq", self.pq.clone())
                .field("server_public_key_fingerprints", vec![Value::Long(fp)]);
            encode_object(&schema, &res).unwrap_or_else(|e| panic!("enc resPQ: {e}"))
        }

        fn server_dh_params_ok(&self, req: &[u8], new_nonce: &[u8; 32]) -> Vec<u8> {
            // Não temos a chave privada RSA real: o servidor de teste confia
            // no req_DH_params e usa o new_nonce lido diretamente do cliente
            // (teste loopback). Verifica ao menos a estrutura TL externa.
            let schema = rz_tl::schema();
            let obj = decode_object(&schema, req).unwrap_or_else(|e| panic!("reqDH: {e}"));
            assert_eq!(obj.name, "req_DH_params");
            assert_eq!(
                obj.get_bytes("p").unwrap_or_default(),
                &863u16.to_be_bytes()
            );
            assert_eq!(
                obj.get_bytes("q").unwrap_or_default(),
                &991u16.to_be_bytes()
            );
            assert_eq!(obj.get_bytes("encrypted_data").map(<[u8]>::len), Some(256));

            let prime = known_dh_prime();
            let g_bytes = 2u32.to_be_bytes().to_vec();
            let g_a = dh_modpow(&g_bytes, &self.a, &prime).unwrap_or_else(|e| panic!("g_a: {e}"));
            let inner = Object::new("server_DH_inner_data")
                .field("nonce", Value::Int128(self.nonce))
                .field("server_nonce", Value::Int128(self.server_nonce))
                .field("g", 2)
                .field("dh_prime", prime)
                .field("g_a", g_a)
                .field("server_time", self.server_time);
            let inner_bytes =
                encode_object(&schema, &inner).unwrap_or_else(|e| panic!("enc inner: {e}"));
            let padding = [0u8; 16];
            let encrypted =
                encrypt_data_with_hash(&inner_bytes, new_nonce, &self.server_nonce, &padding)
                    .unwrap_or_else(|e| panic!("enc answer: {e}"));
            let outer = Object::new("server_DH_params_ok")
                .field("nonce", Value::Int128(self.nonce))
                .field("server_nonce", Value::Int128(self.server_nonce))
                .field("encrypted_answer", encrypted);
            encode_object(&schema, &outer).unwrap_or_else(|e| panic!("enc outer: {e}"))
        }

        fn dh_gen_ok(&mut self, req: &[u8], new_nonce: &[u8; 32]) -> Vec<u8> {
            let schema = rz_tl::schema();
            let obj = decode_object(&schema, req).unwrap_or_else(|e| panic!("setDH: {e}"));
            assert_eq!(obj.name, "set_client_DH_params");
            let encrypted = obj.get_bytes("encrypted_data").unwrap_or_default().to_vec();
            let answer = decrypt_answer_with_hash(&encrypted, new_nonce, &self.server_nonce)
                .unwrap_or_else(|e| panic!("dec client inner: {e}"));
            let inner = decode_object(&schema, &answer)
                .unwrap_or_else(|e| panic!("parse client inner: {e}"));
            assert_eq!(inner.name, "client_DH_inner_data");
            let g_b = inner.get_bytes("g_b").unwrap_or_default();
            let prime = known_dh_prime();
            let key = dh_modpow(g_b, &self.a, &prime).unwrap_or_else(|e| panic!("server key: {e}"));
            let key_arr: [u8; 256] = key.try_into().unwrap_or([0; 256]);
            self.auth_key = Some(key_arr.to_vec());

            let hash = new_nonce_hash(new_nonce, 1, &key_arr);
            let res = Object::new("dh_gen_ok")
                .field("nonce", Value::Int128(self.nonce))
                .field("server_nonce", Value::Int128(self.server_nonce))
                .field("new_nonce_hash1", hash.to_vec());
            encode_object(&schema, &res).unwrap_or_else(|e| panic!("enc dh_gen_ok: {e}"))
        }
    }

    #[test]
    fn full_handshake_loopback() {
        let mut client = Handshake::new(2).unwrap_or_else(|e| panic!("{e}"));
        let mut server = FakeServer::new();
        let new_nonce = *client.test_new_nonce();

        let req1 = client.start().unwrap_or_else(|e| panic!("start: {e}"));
        let res1 = server.res_pq(&req1);
        let req2 = client
            .handle_res_pq(&res1)
            .unwrap_or_else(|e| panic!("res_pq: {e}"));

        let res2 = server.server_dh_params_ok(&req2, &new_nonce);
        let req3 = client
            .handle_server_dh(&res2, 1_699_999_000)
            .unwrap_or_else(|e| panic!("server_dh: {e}"));

        let res3 = server.dh_gen_ok(&req3, &new_nonce);
        let outcome = client
            .handle_dh_gen(&res3)
            .unwrap_or_else(|e| panic!("dh_gen: {e}"));
        let DhGenOutcome::Done(result) = outcome else {
            panic!("esperava Done");
        };

        assert_eq!(
            result.auth_key.as_slice(),
            server.auth_key.unwrap_or_default().as_slice(),
            "auth key do cliente e do servidor precisam ser idênticas"
        );
        assert_eq!(result.time_offset, 1000);
        assert_eq!(result.dc, 2);
        // salt = new_nonce[0..8] XOR server_nonce[0..8]
        let mut expected_salt = [0u8; 8];
        for i in 0..8 {
            expected_salt[i] = new_nonce[i] ^ 9;
        }
        assert_eq!(result.server_salt, i64::from_le_bytes(expected_salt));
    }
}
