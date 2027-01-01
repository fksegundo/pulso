//! Chaves RSA públicas oficiais dos DCs e padding RSA do handshake.
//!
//! A chave embutida é a chave pública principal documentada/usada pelos
//! clientes Telegram. O fingerprint é calculado sobre a serialização TL
//! `rsa_public_key n:string e:string`, não sobre o PEM.

use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

use crate::bigint::{be_lt, modpow_be, trim_be};
use crate::error::{MtError, Result};
use crate::ige;

/// Modulus RSA-2048 principal do Telegram (big-endian).
pub const MAIN_RSA_MODULUS_HEX: &str = concat!(
    "E8BB3305C0B52C6CF2AFDF7637313489E63E05268E5BADB601AF417786472E5F93",
    "B85438968E20E6729A301C0AFC121BF7151F834436F7FDA680847A66BF64ACCEC7",
    "8EE21C0B316F0EDAFE2F41908DA7BD1F4A5107638EEB67040ACE472A14F90D9F7C",
    "2B7DEF99688BA3073ADB5750BB02964902A359FE745D8170E36876D4FD8A5D41B2",
    "A76CBFF9A13267EB9580B2D06D10357448D20D9DA2191CB5D8C93982961CDFDEDA",
    "629E37F1FB09A0722027696032FE61ED663DB7A37F6F263D370F69DB53A0DC0A17",
    "48BDAAFF6209D5645485E6E001D1953255757E4B8E42813347B11DA6AB500FD0AC",
    "E7E6DFA3736199CCAF9397ED0745A427DCFA6CD67BCB1ACFF3"
);

fn hex_decode(text: &str) -> Vec<u8> {
    (0..text.len())
        .step_by(2)
        .filter_map(|i| u8::from_str_radix(&text[i..i + 2], 16).ok())
        .collect()
}

/// Chave pública RSA de um DC.
#[derive(Clone, Debug)]
pub struct RsaPublicKey {
    pub modulus: Vec<u8>,
    pub exponent: Vec<u8>,
    pub fingerprint: i64,
}

/// Chaves embutidas confiáveis. Hoje o Telegram mantém uma única chave
/// principal ativa; fingerprints desconhecidos são rejeitados em vez de
/// aceitar uma chave controlada pela rede.
#[must_use]
pub fn server_public_keys() -> Vec<RsaPublicKey> {
    let modulus = hex_decode(MAIN_RSA_MODULUS_HEX);
    let exponent = vec![0x01, 0x00, 0x01];
    let fingerprint = rsa_fingerprint(&modulus, &exponent);
    vec![RsaPublicKey {
        modulus,
        exponent,
        fingerprint,
    }]
}

fn tl_bytes(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    if bytes.len() <= 253 {
        out.push(bytes.len() as u8);
    } else {
        let len = bytes.len() as u32;
        out.push(254);
        out.extend_from_slice(&len.to_le_bytes()[..3]);
    }
    out.extend_from_slice(bytes);
    let written = if bytes.len() <= 253 {
        1 + bytes.len()
    } else {
        4 + bytes.len()
    };
    out.extend(std::iter::repeat_n(0, (4 - written % 4) % 4));
    out
}

/// Fingerprint `MTProto` da chave: `SHA1(TL(n)+TL(e))`, bytes 12..20 como i64 `LE`.
#[must_use]
pub fn rsa_fingerprint(modulus: &[u8], exponent: &[u8]) -> i64 {
    let mut encoded = tl_bytes(trim_be(modulus));
    encoded.extend_from_slice(&tl_bytes(trim_be(exponent)));
    let digest = sha1::Sha1::digest(&encoded);
    i64::from_le_bytes([
        digest[12], digest[13], digest[14], digest[15], digest[16], digest[17], digest[18],
        digest[19],
    ])
}

/// Seleciona uma chave embutida dentre os fingerprints oferecidos pelo servidor.
pub fn select_key(fingerprints: &[i64]) -> Result<RsaPublicKey> {
    let keys = server_public_keys();
    for offered in fingerprints {
        if let Some(key) = keys.iter().find(|key| key.fingerprint == *offered) {
            return Ok(key.clone());
        }
    }
    Err(MtError::UnknownRsaFingerprint(
        fingerprints.first().copied().unwrap_or(0),
    ))
}

fn random_bytes(len: usize) -> Result<Vec<u8>> {
    let mut out = vec![0u8; len];
    getrandom::fill(&mut out).map_err(|_| MtError::Rng)?;
    Ok(out)
}

/// Implementação exata de `RSA_PAD(data, server_public_key)` do `MTProto` 2.0.
pub fn rsa_pad(data: &[u8], key: &RsaPublicKey) -> Result<Vec<u8>> {
    if data.len() > 144 {
        return Err(MtError::InvalidLength("dados RSA_PAD excedem 144 bytes"));
    }
    let padding_len = 192 - data.len();
    let padding = random_bytes(padding_len)?;
    let mut data_with_padding = Vec::with_capacity(192);
    data_with_padding.extend_from_slice(data);
    data_with_padding.extend_from_slice(&padding);
    rsa_pad_padded(&data_with_padding, key, random_bytes)
}

/// Variante injetável para testes deterministicos. `data_with_padding` precisa
/// já ter exatamente 192 bytes (`data + padding` da especificação).
pub fn rsa_pad_padded(
    data_with_padding: &[u8],
    key: &RsaPublicKey,
    mut randomness: impl FnMut(usize) -> Result<Vec<u8>>,
) -> Result<Vec<u8>> {
    if data_with_padding.len() != 192 {
        return Err(MtError::InvalidLength(
            "RSA_PAD exige 192 bytes após padding",
        ));
    }
    let mut reversed = data_with_padding.to_owned();
    reversed.reverse();
    for _attempt in 0..64 {
        let temp_key = randomness(32)?;
        if temp_key.len() != 32 {
            return Err(MtError::InvalidLength("temp_key RSA_PAD"));
        }
        let mut hash_input = Vec::with_capacity(224);
        hash_input.extend_from_slice(&temp_key);
        hash_input.extend_from_slice(data_with_padding);
        let digest = Sha256::digest(&hash_input);
        let mut data_with_hash = Vec::with_capacity(224);
        data_with_hash.extend_from_slice(&reversed);
        data_with_hash.extend_from_slice(&digest);
        let zero_iv = [0u8; 32];
        let temp_key_arr: [u8; 32] = temp_key
            .as_slice()
            .try_into()
            .map_err(|_| MtError::InvalidLength("temp_key RSA_PAD"))?;
        let aes_encrypted = ige::encrypt(&data_with_hash, &temp_key_arr, &zero_iv)?;
        let mask = Sha256::digest(&aes_encrypted);
        let mut key_aes_encrypted = Vec::with_capacity(256);
        for i in 0..32 {
            key_aes_encrypted.push(temp_key[i] ^ mask[i]);
        }
        key_aes_encrypted.extend_from_slice(&aes_encrypted);
        if !be_lt(&key_aes_encrypted, &key.modulus) {
            continue;
        }
        return modpow_be(&key_aes_encrypted, &key.exponent, &key.modulus, 2048);
    }
    Err(MtError::InvalidValue(
        "RSA_PAD não encontrou valor abaixo do modulus".into(),
    ))
}

/// Verifica um fingerprint recebido em tempo constante por byte serializado.
#[must_use]
pub fn fingerprint_matches(received: i64, embedded: i64) -> bool {
    received.to_le_bytes().ct_eq(&embedded.to_le_bytes()).into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn production_key_fingerprint_matches_documented_wire_value() {
        let keys = server_public_keys();
        assert_eq!(keys.len(), 1);
        let key = &keys[0];
        assert_eq!(
            key.fingerprint.to_le_bytes(),
            [0x85, 0xfd, 0x64, 0xde, 0x85, 0x1d, 0x9d, 0xd0]
        );
    }

    #[test]
    fn rsa_pad_produces_256_bytes() {
        let key = &server_public_keys()[0];
        let padded = rsa_pad(b"teste", key).unwrap_or_default();
        assert_eq!(padded.len(), 256);
    }
}
