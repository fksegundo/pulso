//! Sessão cifrada `MTProto` 2.0 (sans-io).

use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use zeroize::Zeroizing;

use crate::error::{MtError, Result};
use crate::ige;

/// Chave AES e IV derivados de `auth_key`+`msg_key`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AesKeyIv {
    pub key: [u8; 32],
    pub iv: [u8; 32],
}

fn x_for_direction(outgoing_client_to_server: bool) -> usize {
    if outgoing_client_to_server {
        0
    } else {
        8
    }
}

/// `msg_key` `MTProto` 2.0: `SHA256(auth_key[88+x..120] + plaintext)[8..24]`.
#[must_use]
pub fn compute_msg_key(
    auth_key: &[u8; 256],
    plaintext: &[u8],
    outgoing_client_to_server: bool,
) -> [u8; 16] {
    let x = x_for_direction(outgoing_client_to_server);
    let mut input = Vec::with_capacity(32 + plaintext.len());
    input.extend_from_slice(&auth_key[88 + x..88 + x + 32]);
    input.extend_from_slice(plaintext);
    let digest = Sha256::digest(&input);
    let mut out = [0u8; 16];
    out.copy_from_slice(&digest[8..24]);
    out
}

/// Digest completo usado no `msg_key` — necessário para quick ack.
#[must_use]
pub fn compute_msg_key_large(
    auth_key: &[u8; 256],
    plaintext: &[u8],
    outgoing_client_to_server: bool,
) -> [u8; 32] {
    let x = x_for_direction(outgoing_client_to_server);
    let mut input = Vec::with_capacity(32 + plaintext.len());
    input.extend_from_slice(&auth_key[88 + x..88 + x + 32]);
    input.extend_from_slice(plaintext);
    Sha256::digest(&input).into()
}

/// Deriva `(aes_key, aes_iv)` conforme `MTProto` 2.0.
#[must_use]
pub fn derive_key_iv(
    auth_key: &[u8; 256],
    msg_key: &[u8; 16],
    outgoing_client_to_server: bool,
) -> AesKeyIv {
    let x = x_for_direction(outgoing_client_to_server);
    let mut input_a = Vec::with_capacity(52);
    input_a.extend_from_slice(msg_key);
    input_a.extend_from_slice(&auth_key[x..x + 36]);
    let sha_a = Sha256::digest(&input_a);

    let mut input_b = Vec::with_capacity(52);
    input_b.extend_from_slice(&auth_key[40 + x..40 + x + 36]);
    input_b.extend_from_slice(msg_key);
    let sha_b = Sha256::digest(&input_b);

    let mut key = [0u8; 32];
    key[..8].copy_from_slice(&sha_a[..8]);
    key[8..24].copy_from_slice(&sha_b[8..24]);
    key[24..].copy_from_slice(&sha_a[24..]);

    let mut iv = [0u8; 32];
    iv[..8].copy_from_slice(&sha_b[..8]);
    iv[8..24].copy_from_slice(&sha_a[8..24]);
    iv[24..].copy_from_slice(&sha_b[24..]);
    AesKeyIv { key, iv }
}

/// Mensagem interna de um container `MTProto`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContainerMessage {
    pub msg_id: i64,
    pub seq_no: i32,
    pub body: Vec<u8>,
}

/// Codifica `msg_container`. Diferente de vetores `TL` normais, o formato real
/// não leva o construtor `vector`: construtor + count + entradas.
pub fn encode_container(messages: &[ContainerMessage]) -> Result<Vec<u8>> {
    if messages.len() > 1024 {
        return Err(MtError::InvalidLength("container excede 1024 mensagens"));
    }
    let mut out = Vec::new();
    out.extend_from_slice(&rz_tl::mtproto::MSG_CONTAINER_ID.to_le_bytes());
    out.extend_from_slice(&(messages.len() as i32).to_le_bytes());
    for message in messages {
        let len = i32::try_from(message.body.len())
            .map_err(|_| MtError::InvalidLength("mensagem de container"))?;
        out.extend_from_slice(&message.msg_id.to_le_bytes());
        out.extend_from_slice(&message.seq_no.to_le_bytes());
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(&message.body);
    }
    Ok(out)
}

/// Decodifica um payload `msg_container` já sem cifra de transporte.
pub fn decode_container(payload: &[u8]) -> Result<Vec<ContainerMessage>> {
    if payload.len() < 8 {
        return Err(MtError::MalformedMessage("container curto"));
    }
    if u32::from_le_bytes([payload[0], payload[1], payload[2], payload[3]])
        != rz_tl::mtproto::MSG_CONTAINER_ID
    {
        return Err(MtError::MalformedMessage("não é msg_container"));
    }
    let count = i32::from_le_bytes([payload[4], payload[5], payload[6], payload[7]]);
    if !(0..=1024).contains(&count) {
        return Err(MtError::MalformedMessage("count inválido em container"));
    }
    let mut pos = 8usize;
    let mut out = Vec::with_capacity(count as usize);
    for _ in 0..count {
        if payload.len().saturating_sub(pos) < 16 {
            return Err(MtError::MalformedMessage("entrada curta em container"));
        }
        let msg_id = i64::from_le_bytes(
            payload[pos..pos + 8]
                .try_into()
                .map_err(|_| MtError::MalformedMessage("msg_id em container"))?,
        );
        let seq_no = i32::from_le_bytes(
            payload[pos + 8..pos + 12]
                .try_into()
                .map_err(|_| MtError::MalformedMessage("seq_no em container"))?,
        );
        let len = i32::from_le_bytes(
            payload[pos + 12..pos + 16]
                .try_into()
                .map_err(|_| MtError::MalformedMessage("len em container"))?,
        );
        if len < 0 {
            return Err(MtError::MalformedMessage("len negativo em container"));
        }
        pos += 16;
        let len = len as usize;
        if payload.len().saturating_sub(pos) < len {
            return Err(MtError::MalformedMessage("corpo truncado em container"));
        }
        out.push(ContainerMessage {
            msg_id,
            seq_no,
            body: payload[pos..pos + len].to_vec(),
        });
        pos += len;
    }
    if pos != payload.len() {
        return Err(MtError::MalformedMessage("lixo após container"));
    }
    Ok(out)
}

/// Mensagem interna decifrada.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlainMessage {
    pub server_salt: i64,
    pub session_id: i64,
    pub msg_id: i64,
    pub seq_no: i32,
    pub payload: Vec<u8>,
    pub padding_len: usize,
}

/// Pacote cifrado pronto para o transporte.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EncryptedPacket {
    pub bytes: Vec<u8>,
    pub msg_id: i64,
    pub msg_key: [u8; 16],
    pub quick_ack_token: u32,
}

/// Sessão `MTProto`. O relógio é fornecido em cada chamada, preservando sans-io.
#[derive(Clone)]
pub struct Session {
    auth_key: Zeroizing<[u8; 256]>,
    auth_key_id: i64,
    pub server_salt: i64,
    pub session_id: i64,
    seq_no: u32,
    last_msg_id: i64,
}

impl Session {
    #[must_use]
    pub fn new(auth_key: [u8; 256], server_salt: i64, session_id: i64) -> Self {
        let auth_key = Zeroizing::new(auth_key);
        let auth_key_id = crate::dh::auth_key_id(&auth_key);
        Self {
            auth_key,
            auth_key_id,
            server_salt,
            session_id,
            seq_no: 0,
            last_msg_id: 0,
        }
    }

    #[must_use]
    pub fn auth_key_id(&self) -> i64 {
        self.auth_key_id
    }

    #[must_use]
    pub fn auth_key(&self) -> &[u8; 256] {
        &self.auth_key
    }

    /// Gera um `msg_id` monotônico, divisível por 4 e com fração não nula.
    pub fn next_msg_id(&mut self, unix_time_ms: i64) -> i64 {
        let secs = unix_time_ms.div_euclid(1000);
        let millis = unix_time_ms.rem_euclid(1000) as u64;
        let mut lower = ((u128::from(millis) * (1u128 << 32)) / 1000) as u64;
        lower &= !3u64;
        if lower == 0 {
            lower = 4;
        }
        let mut id = ((secs as u64) << 32) | lower;
        let minimum = self.last_msg_id.saturating_add(4).max(4);
        if (id as i64) <= self.last_msg_id {
            id = minimum as u64;
        }
        let id = id as i64;
        self.last_msg_id = id;
        id
    }

    /// Próximo `seq_no` de `MTProto`. RPCs e conteúdo são ímpares; containers e
    /// acks são passados com `content_related=false` e ficam pares.
    pub fn next_seq_no(&mut self, content_related: bool) -> i32 {
        let current = self.seq_no;
        if content_related {
            self.seq_no = self.seq_no.wrapping_add(1);
            ((current * 2) + 1) as i32
        } else {
            (current * 2) as i32
        }
    }

    /// Cifra um payload TL completo em uma mensagem `MTProto` independente.
    pub fn encrypt(
        &mut self,
        payload: &[u8],
        content_related: bool,
        unix_time_ms: i64,
    ) -> Result<EncryptedPacket> {
        let msg_id = self.next_msg_id(unix_time_ms);
        let seq_no = self.next_seq_no(content_related);
        self.encrypt_with_ids(payload, msg_id, seq_no)
    }

    /// Cifra com ids explícitos — usado por containers e testes.
    pub fn encrypt_with_ids(
        &self,
        payload: &[u8],
        msg_id: i64,
        seq_no: i32,
    ) -> Result<EncryptedPacket> {
        let len =
            i32::try_from(payload.len()).map_err(|_| MtError::InvalidLength("payload MTProto"))?;
        let mut plain = Vec::with_capacity(32 + payload.len() + 32);
        plain.extend_from_slice(&self.server_salt.to_le_bytes());
        plain.extend_from_slice(&self.session_id.to_le_bytes());
        plain.extend_from_slice(&msg_id.to_le_bytes());
        plain.extend_from_slice(&seq_no.to_le_bytes());
        plain.extend_from_slice(&len.to_le_bytes());
        plain.extend_from_slice(payload);

        let mut padding_len = (16 - plain.len() % 16) % 16;
        if padding_len < 12 {
            padding_len += 16;
        }
        let mut padding = vec![0u8; padding_len];
        getrandom::fill(&mut padding).map_err(|_| MtError::Rng)?;
        plain.extend_from_slice(&padding);

        let large = compute_msg_key_large(&self.auth_key, &plain, true);
        let mut msg_key = [0u8; 16];
        msg_key.copy_from_slice(&large[8..24]);
        let key_iv = derive_key_iv(&self.auth_key, &msg_key, true);
        let encrypted = ige::encrypt(&plain, &key_iv.key, &key_iv.iv)?;
        let mut bytes = Vec::with_capacity(24 + encrypted.len());
        bytes.extend_from_slice(&self.auth_key_id.to_le_bytes());
        bytes.extend_from_slice(&msg_key);
        bytes.extend_from_slice(&encrypted);
        let quick_ack_token =
            u32::from_le_bytes([large[0], large[1], large[2], large[3]]) | 0x8000_0000;
        Ok(EncryptedPacket {
            bytes,
            msg_id,
            msg_key,
            quick_ack_token,
        })
    }

    /// Cifra várias mensagens em um único `msg_container`.
    ///
    /// Cada entrada é `(payload, content_related)`; os ids internos são
    /// alocados primeiro e o container recebe `msg_id` maior que todos eles,
    /// como exige a especificação. O container em si não é content-related.
    pub fn encrypt_container(
        &mut self,
        messages: &[(Vec<u8>, bool)],
        unix_time_ms: i64,
    ) -> Result<EncryptedPacket> {
        if messages.is_empty() {
            return Err(MtError::InvalidLength("container vazio"));
        }
        if messages.len() == 1 {
            return self.encrypt(&messages[0].0, messages[0].1, unix_time_ms);
        }
        let mut entries = Vec::with_capacity(messages.len());
        for (payload, content) in messages {
            let msg_id = self.next_msg_id(unix_time_ms);
            let seq_no = self.next_seq_no(*content);
            entries.push(ContainerMessage {
                msg_id,
                seq_no,
                body: payload.clone(),
            });
        }
        let container = encode_container(&entries)?;
        let container_id = self.next_msg_id(unix_time_ms);
        let container_seq = self.next_seq_no(false);
        self.encrypt_with_ids(&container, container_id, container_seq)
    }

    /// Decifra e valida uma mensagem vinda do servidor.
    pub fn decrypt(&self, packet: &[u8]) -> Result<PlainMessage> {
        if packet.len() < 24 + 16 || packet.len() % 16 != 8 {
            // auth_key_id+msg_key são 24 bytes; o restante precisa ser múltiplo de 16.
            return Err(MtError::MalformedMessage("tamanho externo inválido"));
        }
        let auth_key_id = i64::from_le_bytes(
            packet[..8]
                .try_into()
                .map_err(|_| MtError::MalformedMessage("auth_key_id"))?,
        );
        if auth_key_id != self.auth_key_id {
            return Err(MtError::AuthKeyIdMismatch);
        }
        let mut msg_key = [0u8; 16];
        msg_key.copy_from_slice(&packet[8..24]);
        let key_iv = derive_key_iv(&self.auth_key, &msg_key, false);
        let plain = ige::decrypt(&packet[24..], &key_iv.key, &key_iv.iv)?;
        let expected = compute_msg_key(&self.auth_key, &plain, false);
        if !bool::from(expected.ct_eq(&msg_key)) {
            return Err(MtError::MsgKeyMismatch);
        }
        if plain.len() < 32 + 12 {
            return Err(MtError::MalformedMessage("plaintext curto"));
        }
        let server_salt = i64::from_le_bytes(
            plain[0..8]
                .try_into()
                .map_err(|_| MtError::MalformedMessage("salt"))?,
        );
        let session_id = i64::from_le_bytes(
            plain[8..16]
                .try_into()
                .map_err(|_| MtError::MalformedMessage("session"))?,
        );
        if session_id != self.session_id {
            return Err(MtError::MalformedMessage("session_id não confere"));
        }
        let msg_id = i64::from_le_bytes(
            plain[16..24]
                .try_into()
                .map_err(|_| MtError::MalformedMessage("msg_id"))?,
        );
        if (msg_id & 1) == 0 {
            return Err(MtError::MalformedMessage(
                "msg_id de servidor deve ser ímpar",
            ));
        }
        let seq_no = i32::from_le_bytes(
            plain[24..28]
                .try_into()
                .map_err(|_| MtError::MalformedMessage("seq_no"))?,
        );
        let len = i32::from_le_bytes(
            plain[28..32]
                .try_into()
                .map_err(|_| MtError::MalformedMessage("len"))?,
        );
        if len < 0 || len % 4 != 0 || 32usize.saturating_add(len as usize) > plain.len() {
            return Err(MtError::MalformedMessage("message_data_length inválido"));
        }
        let end = 32 + len as usize;
        let padding_len = plain.len() - end;
        if !(12..=1024).contains(&padding_len) {
            return Err(MtError::MalformedMessage(
                "padding MTProto 2.0 fora da faixa 12..=1024",
            ));
        }
        Ok(PlainMessage {
            server_salt,
            session_id,
            msg_id,
            seq_no,
            payload: plain[32..end].to_vec(),
            padding_len,
        })
    }
}

/// Mensagem plaintext usada apenas no handshake de auth key.
#[must_use]
pub fn encode_plain_message(payload: &[u8], msg_id: i64) -> Vec<u8> {
    let mut out = Vec::with_capacity(20 + payload.len());
    out.extend_from_slice(&0i64.to_le_bytes());
    out.extend_from_slice(&msg_id.to_le_bytes());
    out.extend_from_slice(&(payload.len() as i32).to_le_bytes());
    out.extend_from_slice(payload);
    out
}

/// Decodifica mensagem plaintext do handshake.
pub fn decode_plain_message(packet: &[u8]) -> Result<(i64, Vec<u8>)> {
    if packet.len() < 20 {
        return Err(MtError::MalformedMessage("plaintext handshake curto"));
    }
    if packet[..8] != [0u8; 8] {
        return Err(MtError::MalformedMessage(
            "auth_key_id plaintext não é zero",
        ));
    }
    let msg_id = i64::from_le_bytes(
        packet[8..16]
            .try_into()
            .map_err(|_| MtError::MalformedMessage("msg_id plaintext"))?,
    );
    let len = i32::from_le_bytes(
        packet[16..20]
            .try_into()
            .map_err(|_| MtError::MalformedMessage("len plaintext"))?,
    );
    if len < 0 || packet.len() != 20 + len as usize {
        return Err(MtError::MalformedMessage("len plaintext inválido"));
    }
    Ok((msg_id, packet[20..].to_vec()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(text: &str) -> Vec<u8> {
        (0..text.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&text[i..i + 2], 16))
            .collect::<std::result::Result<Vec<_>, _>>()
            .unwrap_or_default()
    }

    #[test]
    fn key_derivation_matches_reference_vectors() {
        let mut auth = [0u8; 256];
        for (i, b) in auth.iter_mut().enumerate() {
            *b = i as u8;
        }
        let msg_key: [u8; 16] = hex("0102030405060708090a0b0c0d0e0f10")
            .try_into()
            .unwrap_or([0; 16]);
        let outgoing = derive_key_iv(&auth, &msg_key, true);
        assert_eq!(
            outgoing.key.as_slice(),
            hex("c10580a979b98ec23c2204807678f45d86837aece13d8a546fde9fe79a30f1e8").as_slice()
        );
        assert_eq!(
            outgoing.iv.as_slice(),
            hex("8e8d2f52324f4b47f7bbcca22b95c783d201bdb1782496189bae79741609b1fa").as_slice()
        );
        let incoming = derive_key_iv(&auth, &msg_key, false);
        assert_eq!(
            incoming.key.as_slice(),
            hex("839fb0d0c0916687c905e2ece890394f95f10f1fa1c983113d6900e23422c789").as_slice()
        );
    }

    #[test]
    fn msg_key_matches_reference_vector() {
        let mut auth = [0u8; 256];
        for (i, b) in auth.iter_mut().enumerate() {
            *b = i as u8;
        }
        let plain = hex("deadbeefcafebabe00112233445566778899aabbccddeeff");
        // x=8 (server -> client) é a direção de entrada no cliente.
        assert_eq!(
            compute_msg_key(&auth, &plain, false).as_slice(),
            hex("ae2260b89043736d15fee759e7a8c17d").as_slice()
        );
    }

    #[test]
    fn container_roundtrip() {
        let entries = vec![ContainerMessage {
            msg_id: 123,
            seq_no: 1,
            body: vec![1, 2, 3],
        }];
        let encoded = encode_container(&entries).unwrap_or_default();
        assert_eq!(decode_container(&encoded).unwrap_or_default(), entries);
    }
}

#[cfg(test)]
mod loopback_tests {
    use super::*;

    /// Loopback de sessão: decifra uma mensagem de saída usando a derivação
    /// espelhada (x=0), como o servidor faria — valida integridade do fluxo
    /// completo encrypt→wire→decrypt e a detecção de adulteração.
    #[test]
    fn session_wire_roundtrip() {
        let mut key = [0u8; 256];
        getrandom::fill(&mut key).unwrap_or(());
        let mut client = Session::new(key, 12345, 777);
        let packet = client
            .encrypt(b"payload rpc de teste", true, 1_700_000_000_000)
            .unwrap_or_else(|e| panic!("encrypt: {e}"));

        // Lado servidor: mesma auth key, decifra com x=0 (cliente→servidor).
        let wire = &packet.bytes;
        assert_eq!(&wire[..8], &client.auth_key_id().to_le_bytes());
        let mut msg_key = [0u8; 16];
        msg_key.copy_from_slice(&wire[8..24]);
        let key_iv = derive_key_iv(&key, &msg_key, true);
        let plain = crate::ige::decrypt(&wire[24..], &key_iv.key, &key_iv.iv)
            .unwrap_or_else(|e| panic!("ige: {e}"));
        assert_eq!(compute_msg_key(&key, &plain, true), msg_key);
        let len = i32::from_le_bytes([plain[28], plain[29], plain[30], plain[31]]) as usize;
        assert_eq!(&plain[32..32 + len], b"payload rpc de teste");
        // msg_id divisível por 4 e sessão/salt corretos
        let msg_id = i64::from_le_bytes(plain[16..24].try_into().unwrap_or([0; 8]));
        assert_eq!(msg_id % 4, 0);
        assert_eq!(msg_id, packet.msg_id);
        let salt = i64::from_le_bytes(plain[0..8].try_into().unwrap_or([0; 8]));
        assert_eq!(salt, 12345);
        let session = i64::from_le_bytes(plain[8..16].try_into().unwrap_or([0; 8]));
        assert_eq!(session, 777);
        // padding >= 12
        assert!(plain.len() - (32 + len) >= 12);
    }

    #[test]
    fn container_encrypts_multiple() {
        let key = [3u8; 256];
        let mut client = Session::new(key, 1, 2);
        let msgs = vec![(b"rpc um".to_vec(), true), (b"ack service".to_vec(), false)];
        let packet = client
            .encrypt_container(&msgs, 1_700_000_000_000)
            .unwrap_or_else(|e| panic!("container: {e}"));
        assert!(packet.bytes.len() > 24, "pacote cifrado não pode ser vazio");
    }

    /// Cifra uma mensagem como o servidor faria (x=8) — utilitário de teste.
    fn server_encrypt(key: &[u8; 256], salt: i64, session: i64, payload: &[u8]) -> Vec<u8> {
        let mut plain = Vec::new();
        plain.extend_from_slice(&salt.to_le_bytes());
        plain.extend_from_slice(&session.to_le_bytes());
        plain.extend_from_slice(&5i64.to_le_bytes()); // msg_id ímpar (servidor)
        plain.extend_from_slice(&1i32.to_le_bytes());
        plain.extend_from_slice(&(payload.len() as i32).to_le_bytes());
        plain.extend_from_slice(payload);
        while plain.len() % 16 != 0 || plain.len() < 32 + payload.len() + 12 {
            plain.push(0);
        }
        let msg_key = compute_msg_key(key, &plain, false);
        let key_iv = derive_key_iv(key, &msg_key, false);
        let encrypted = crate::ige::encrypt(&plain, &key_iv.key, &key_iv.iv)
            .unwrap_or_else(|e| panic!("ige: {e}"));
        let auth_id = crate::dh::auth_key_id(key);
        let mut out = Vec::new();
        out.extend_from_slice(&auth_id.to_le_bytes());
        out.extend_from_slice(&msg_key);
        out.extend_from_slice(&encrypted);
        out
    }

    #[test]
    fn decrypt_accepts_valid_server_message() {
        let key = [5u8; 256];
        let client = Session::new(key, 1, 2);
        let wire = server_encrypt(&key, 1, 2, b"resposta rpc");
        let msg = client
            .decrypt(&wire)
            .unwrap_or_else(|e| panic!("decrypt: {e}"));
        assert_eq!(msg.payload, b"resposta rpc");
        assert_eq!(msg.session_id, 2);
    }

    #[test]
    fn decrypt_rejects_tampered_ciphertext() {
        let key = [5u8; 256];
        let client = Session::new(key, 1, 2);
        let mut wire = server_encrypt(&key, 1, 2, b"resposta rpc");
        let last = wire.len() - 1;
        wire[last] ^= 1;
        assert!(
            client.decrypt(&wire).is_err(),
            "adulteração deve ser detectada"
        );
    }
}
