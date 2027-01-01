//! Primitivas de derivação e cifragem do Signal Protocol (`HKDF`/HMAC/AES-CBC).

use aes::cipher::{block_padding::Pkcs7, BlockModeDecrypt, BlockModeEncrypt, KeyIvInit};
use aes::Aes256;
use hkdf::Hkdf;
use hmac::{Hmac, Mac};
use sha2::Sha256;
use zeroize::Zeroizing;

use crate::error::{Result, SignalError};

type HmacSha256 = Hmac<Sha256>;

pub fn hmac_sha256(key: &[u8], parts: &[&[u8]]) -> [u8; 32] {
    // new_from_slice só falha com tamanho inválido — HMAC aceita qualquer
    // tamanho de chave, então o erro é inalcançável por construção
    #[allow(clippy::expect_used)]
    let mut mac = <HmacSha256 as Mac>::new_from_slice(key).expect("HMAC aceita qualquer tamanho");
    for part in parts {
        mac.update(part);
    }
    mac.finalize().into_bytes().into()
}

/// `HKDF`-SHA256 RFC 5869.
pub fn hkdf_sha256(salt: &[u8], input: &[u8], info: &[u8], output: &mut [u8]) -> Result<()> {
    Hkdf::<Sha256>::new(Some(salt), input)
        .expand(info, output)
        .map_err(|_| SignalError::Crypto)
}

pub fn hkdf_sha256_zero_salt(input: &[u8], info: &[u8], output: &mut [u8]) -> Result<()> {
    hkdf_sha256(&[0; 32], input, info, output)
}

/// Passo da cadeia de mensagens: (semente da mensagem, próxima chave da cadeia).
pub fn chain_step(key: &[u8; 32]) -> ([u8; 32], [u8; 32]) {
    let seed = hmac_sha256(key, &[&[1]]);
    let next = hmac_sha256(key, &[&[2]]);
    (seed, next)
}

/// Passo da raiz do ratchet: DH já feito vira (nova raiz, chave de cadeia).
pub fn root_step_from_shared(root: &[u8; 32], shared: &[u8; 32]) -> Result<([u8; 32], [u8; 32])> {
    if bool::from(subtle::ConstantTimeEq::ct_eq(&shared[..], &[0u8; 32])) {
        return Err(SignalError::Crypto);
    }
    let mut material = Zeroizing::new([0u8; 64]);
    hkdf_sha256(root, shared, b"WhisperRatchet", &mut *material)?;
    let mut next_root = [0; 32];
    let mut chain = [0; 32];
    next_root.copy_from_slice(&material[..32]);
    chain.copy_from_slice(&material[32..]);
    Ok((next_root, chain))
}

/// Expansão de chave de mensagem 1:1: cipher(32) + mac(32) + iv(16).
pub fn expand_message_keys(seed: &[u8; 32]) -> Result<([u8; 32], [u8; 32], [u8; 16])> {
    let mut material = Zeroizing::new([0u8; 80]);
    hkdf_sha256_zero_salt(seed, b"WhisperMessageKeys", &mut *material)?;
    let mut cipher = [0; 32];
    let mut mac = [0; 32];
    let mut iv = [0; 16];
    cipher.copy_from_slice(&material[..32]);
    mac.copy_from_slice(&material[32..64]);
    iv.copy_from_slice(&material[64..]);
    Ok((cipher, mac, iv))
}

/// Expansão de chave de mensagem de grupo: iv(16) + cipher(32).
pub fn expand_sender_keys(seed: &[u8; 32]) -> Result<([u8; 32], [u8; 16])> {
    let mut material = Zeroizing::new([0u8; 48]);
    hkdf_sha256_zero_salt(seed, b"WhisperGroup", &mut *material)?;
    let mut iv = [0; 16];
    let mut cipher = [0; 32];
    iv.copy_from_slice(&material[..16]);
    cipher.copy_from_slice(&material[16..]);
    Ok((cipher, iv))
}

pub fn encrypt_cbc(key: &[u8; 32], iv: &[u8; 16], plaintext: &[u8]) -> Vec<u8> {
    cbc::Encryptor::<Aes256>::new(key.into(), iv.into()).encrypt_padded_vec::<Pkcs7>(plaintext)
}

pub fn decrypt_cbc(key: &[u8; 32], iv: &[u8; 16], ciphertext: &[u8]) -> Result<Vec<u8>> {
    cbc::Decryptor::<Aes256>::new(key.into(), iv.into())
        .decrypt_padded_vec::<Pkcs7>(ciphertext)
        .map_err(|_| SignalError::InvalidCiphertext)
}
