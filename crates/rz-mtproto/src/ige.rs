//! AES-256-IGE, modo exigido pelo `MTProto`.

use aes::cipher::{BlockCipherDecrypt, BlockCipherEncrypt, KeyInit};
use aes::Aes256;

use crate::error::{MtError, Result};

const BLOCK: usize = 16;

fn xor_block(block: &mut [u8; BLOCK], other: &[u8; BLOCK]) {
    for (a, b) in block.iter_mut().zip(other) {
        *a ^= *b;
    }
}

/// Cifra `data` (múltiplo de 16 bytes) com AES-256-IGE.
pub fn encrypt(data: &[u8], key: &[u8; 32], iv: &[u8; 32]) -> Result<Vec<u8>> {
    if !data.len().is_multiple_of(BLOCK) {
        return Err(MtError::InvalidLength("AES-IGE exige múltiplo de 16 bytes"));
    }
    let cipher = Aes256::new(key.into());
    let mut out = Vec::with_capacity(data.len());
    let mut prev_cipher: [u8; BLOCK] = iv[..BLOCK]
        .try_into()
        .map_err(|_| MtError::InvalidLength("iv"))?;
    let mut prev_plain: [u8; BLOCK] = iv[BLOCK..]
        .try_into()
        .map_err(|_| MtError::InvalidLength("iv"))?;
    for plain in data.as_chunks::<BLOCK>().0 {
        let mut block = *plain;
        xor_block(&mut block, &prev_cipher);
        cipher.encrypt_block((&mut block).into());
        xor_block(&mut block, &prev_plain);
        out.extend_from_slice(&block);
        prev_cipher = block;
        prev_plain = *plain;
    }
    Ok(out)
}

/// Decifra `data` (múltiplo de 16 bytes) com AES-256-IGE.
pub fn decrypt(data: &[u8], key: &[u8; 32], iv: &[u8; 32]) -> Result<Vec<u8>> {
    if !data.len().is_multiple_of(BLOCK) {
        return Err(MtError::InvalidLength("AES-IGE exige múltiplo de 16 bytes"));
    }
    let cipher = Aes256::new(key.into());
    let mut out = Vec::with_capacity(data.len());
    let mut prev_cipher: [u8; BLOCK] = iv[..BLOCK]
        .try_into()
        .map_err(|_| MtError::InvalidLength("iv"))?;
    let mut prev_plain: [u8; BLOCK] = iv[BLOCK..]
        .try_into()
        .map_err(|_| MtError::InvalidLength("iv"))?;
    for cipher_block in data.as_chunks::<BLOCK>().0 {
        let mut block = *cipher_block;
        xor_block(&mut block, &prev_plain);
        cipher.decrypt_block((&mut block).into());
        xor_block(&mut block, &prev_cipher);
        out.extend_from_slice(&block);
        prev_cipher = *cipher_block;
        prev_plain = block;
    }
    Ok(out)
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
    fn aes_ige_known_vector() {
        let key: [u8; 32] = hex("000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f")
            .try_into()
            .unwrap_or([0; 32]);
        let iv: [u8; 32] = hex("202122232425262728292a2b2c2d2e2f303132333435363738393a3b3c3d3e3f")
            .try_into()
            .unwrap_or([0; 32]);
        let data = hex("48656c6c6f2c204d5450726f746f2049474520626c6f636b2074657374212121");
        let expected = hex("96b63a9dfae901b5b6eea28bed0786e4a8b2a40beb7b9b5393b8e9aaf0b4a537");
        let encrypted = encrypt(&data, &key, &iv).unwrap_or_default();
        assert_eq!(encrypted, expected);
        assert_eq!(decrypt(&encrypted, &key, &iv).unwrap_or_default(), data);
    }
}
