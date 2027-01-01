//! Noise no perfil `WhatsApp` Web: handshake `Noise_XX_25519_AESGCM_SHA256`
//! com prologo binário proprio, seguido de frames AES-GCM com nonce por contador.
//!
//! Sans-io: este crate só transforma bytes. Quem dirige o socket é o rz-client.

#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]
use aes_gcm::aead::{Aead, AeadInOut, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use hkdf::Hkdf;
use sha2::{Digest, Sha256};
use thiserror::Error;
use zeroize::{Zeroize, Zeroizing};

#[derive(Debug, Error)]
pub enum NoiseError {
    #[error("falha de criptografia AEAD")]
    Crypto,
    #[error("resposta de handshake incompleta")]
    IncompleteResponse,
    #[error("certificado do servidor inválido: {0}")]
    CertVerification(String),
    #[error("protobuf do handshake inválido")]
    ProtoDecode,
    #[error("comprimento inesperado em {name}: esperado {expected}, veio {got}")]
    InvalidLength {
        name: &'static str,
        expected: usize,
        got: usize,
    },
}

pub type Result<T> = std::result::Result<T, NoiseError>;

/// Nome do padrão Noise com padding zero até 32 bytes (HASHLEN).
pub const NOISE_PATTERN_XX: &[u8; 32] = b"Noise_XX_25519_AESGCM_SHA256\0\0\0\0";

/// Cabeçalho de conexão: "WA" + versão 6 + versão do dicionário de tokens 3.
pub const WA_CONN_HEADER: [u8; 4] = [b'W', b'A', 6, 3];

/// Chave pública `XEdDSA` raiz da cadeia de certificados Noise do `WhatsApp`.
pub const WA_CERT_PUB_KEY: [u8; 32] = [
    0x14, 0x23, 0x75, 0x57, 0x4d, 0x0a, 0x58, 0x71, 0x66, 0xaa, 0xe7, 0x1e, 0xbe, 0x51, 0x64, 0x37,
    0xc4, 0xa2, 0x8b, 0x73, 0xe3, 0x69, 0x5c, 0x6c, 0xe1, 0xf7, 0xf9, 0x54, 0x5d, 0xa8, 0xee, 0x6b,
];

fn generate_iv(counter: u32) -> [u8; 12] {
    let mut iv = [0u8; 12];
    iv[8..].copy_from_slice(&counter.to_be_bytes());
    iv
}

fn aes(key: &[u8; 32]) -> Aes256Gcm {
    Aes256Gcm::new(key.into())
}

fn extract_expand(salt: &[u8; 32], data: &[u8]) -> (Zeroizing<[u8; 32]>, Zeroizing<[u8; 32]>) {
    let hk = Hkdf::<Sha256>::new(Some(salt), data);
    let mut write = Zeroizing::new([0u8; 32]);
    let mut read = Zeroizing::new([0u8; 32]);
    // 64 bytes cabem no limite de expansão do HKDF-SHA256.
    let mut both = Zeroizing::new([0u8; 64]);
    if hk.expand(&[], &mut *both).is_err() {
        // unreachable na prática: 64 <= 255*32
        unreachable!("hkdf expand de 64 bytes não pode falhar");
    }
    write.copy_from_slice(&both[..32]);
    read.copy_from_slice(&both[32..]);
    (write, read)
}

/// Estado do handshake Noise XX.
pub struct NoiseHandshake {
    hash: [u8; 32],
    salt: [u8; 32],
    key: Aes256Gcm,
    counter: u32,
}

impl NoiseHandshake {
    /// Inicializa com o padrão e autentica o cabeçalho de conexão WA.
    pub fn new() -> Self {
        let hash: [u8; 32] = *NOISE_PATTERN_XX;
        let mut hs = Self {
            hash,
            salt: hash,
            key: aes(&hash),
            counter: 0,
        };
        hs.authenticate(&WA_CONN_HEADER);
        hs
    }

    /// Encadeia dados autenticados no hash do handshake.
    pub fn authenticate(&mut self, data: &[u8]) {
        let mut hasher = Sha256::new();
        hasher.update(self.hash);
        hasher.update(data);
        self.hash = hasher.finalize().into();
    }

    fn next_counter(&mut self) -> Result<u32> {
        let c = self.counter;
        self.counter = self.counter.checked_add(1).ok_or(NoiseError::Crypto)?;
        Ok(c)
    }

    /// Cifra no contexto do handshake (AD = hash corrente) e encadeia.
    pub fn encrypt(&mut self, plaintext: &[u8]) -> Result<Vec<u8>> {
        let nonce = generate_iv(self.next_counter()?);
        let ciphertext = self
            .key
            .encrypt(
                &Nonce::from(nonce),
                Payload {
                    msg: plaintext,
                    aad: &self.hash,
                },
            )
            .map_err(|_| NoiseError::Crypto)?;
        self.authenticate(&ciphertext);
        Ok(ciphertext)
    }

    /// Decifra no contexto do handshake e encadeia o ciphertext no hash.
    pub fn decrypt(&mut self, ciphertext: &[u8]) -> Result<Vec<u8>> {
        let nonce = generate_iv(self.next_counter()?);
        let plaintext = self
            .key
            .decrypt(
                &Nonce::from(nonce),
                Payload {
                    msg: ciphertext,
                    aad: &self.hash,
                },
            )
            .map_err(|_| NoiseError::Crypto)?;
        self.authenticate(ciphertext);
        Ok(plaintext)
    }

    /// Mistura um segredo DH na chave do handshake.
    pub fn mix_into_key(&mut self, data: &[u8]) {
        self.counter = 0;
        let (write, read) = extract_expand(&self.salt, data);
        self.salt = *write;
        self.key = aes(&read);
    }

    /// X25519 + mistura.
    pub fn mix_shared_secret(&mut self, private: &[u8; 32], public: &[u8; 32]) -> Result<()> {
        let shared =
            Zeroizing::new(rz_signal::agreement(private, public).map_err(|_| NoiseError::Crypto)?);
        self.mix_into_key(&*shared);
        Ok(())
    }

    /// Finaliza o handshake: extrai as chaves de transporte.
    pub fn finish(self) -> NoiseCiphers {
        let (write, read) = extract_expand(&self.salt, &[]);
        NoiseCiphers {
            write: FrameCipher::new(&write),
            read: FrameCipher::new(&read),
        }
    }
}

impl Drop for NoiseHandshake {
    fn drop(&mut self) {
        self.salt.zeroize();
    }
}

impl Default for NoiseHandshake {
    fn default() -> Self {
        Self::new()
    }
}

/// Cifra de frames pós-handshake: AES-GCM com IV derivado de contador e sem AD.
pub struct FrameCipher {
    key: Aes256Gcm,
    counter: u32,
}

impl FrameCipher {
    fn new(key: &[u8; 32]) -> Self {
        Self {
            key: aes(key),
            counter: 0,
        }
    }

    pub fn encrypt(&mut self, plaintext: &[u8]) -> Result<Vec<u8>> {
        let next = self.counter.checked_add(1).ok_or(NoiseError::Crypto)?;
        let nonce = generate_iv(self.counter);
        self.counter = next;
        self.key
            .encrypt(&Nonce::from(nonce), plaintext)
            .map_err(|_| NoiseError::Crypto)
    }

    pub fn decrypt(&mut self, ciphertext: &[u8]) -> Result<Vec<u8>> {
        let next = self.counter.checked_add(1).ok_or(NoiseError::Crypto)?;
        let nonce = generate_iv(self.counter);
        self.counter = next;
        self.key
            .decrypt(&Nonce::from(nonce), ciphertext)
            .map_err(|_| NoiseError::Crypto)
    }

    /// Decifra no lugar, evitando cópia — útil no laço de leitura.
    pub fn decrypt_in_place(&mut self, data: &mut Vec<u8>) -> Result<()> {
        let next = self.counter.checked_add(1).ok_or(NoiseError::Crypto)?;
        let nonce = generate_iv(self.counter);
        self.counter = next;
        self.key
            .decrypt_in_place(&Nonce::from(nonce), &[], data)
            .map_err(|_| NoiseError::Crypto)
    }
}

/// Par de cifras de transporte após o handshake.
pub struct NoiseCiphers {
    pub write: FrameCipher,
    pub read: FrameCipher,
}

#[cfg(test)]
mod tests {
    // testes podem panicar — unwrap/expect são a forma idiomática de falhar
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    #[test]
    fn padrao_tem_32_bytes() {
        assert_eq!(NOISE_PATTERN_XX.len(), 32);
    }

    #[test]
    fn encrypt_decrypt_handshake_roundtrip() {
        // duas partes com o mesmo estado inicial convergem
        let mut a = NoiseHandshake::new();
        let mut b = NoiseHandshake::new();
        let eph = [7u8; 32];
        a.authenticate(&eph);
        b.authenticate(&eph);

        let ct = a.encrypt(b"ola").unwrap();
        let pt = b.decrypt(&ct).unwrap();
        assert_eq!(pt, b"ola");
    }

    #[test]
    fn mix_reseta_contador_e_mantem_sincronia() {
        let mut a = NoiseHandshake::new();
        let mut b = NoiseHandshake::new();
        let priv_a = rz_signal::KeyPair::generate();
        let priv_b = rz_signal::KeyPair::generate();
        a.mix_shared_secret(&priv_a.private, &priv_b.public)
            .unwrap();
        b.mix_shared_secret(&priv_b.private, &priv_a.public)
            .unwrap();

        let ct = a.encrypt(b"depois do mix").unwrap();
        let pt = b.decrypt(&ct).unwrap();
        assert_eq!(pt, b"depois do mix");

        // Os dois lados derivam o mesmo par de chaves; o iniciador escreve
        // com a primeira e lê com a segunda, o respondedor ao contrário.
        // Como a e b executaram as mesmas operações aqui, a leitura do
        // respondedor usa o mesmo material da escrita do iniciador.
        let ca = a.finish();
        let cb = b.finish();
        let mut client_write = ca.write;
        let mut server_read_same_key = cb.write;
        let frame = client_write.encrypt(b"frame").unwrap();
        let plain = server_read_same_key.decrypt(&frame).unwrap();
        assert_eq!(plain, b"frame");

        // e na volta: respondedor escreve com a segunda chave
        let mut server_write = cb.read;
        let mut client_read = ca.read;
        let frame = server_write.encrypt(b"resposta").unwrap();
        let plain = client_read.decrypt(&frame).unwrap();
        assert_eq!(plain, b"resposta");
    }
}
