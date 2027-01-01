//! Helpers internos sobre `crypto-bigint` para inteiros big-endian de 2048 bits.

use crypto_bigint::modular::BoxedMontyParams;
use crypto_bigint::{BoxedUint, NonZero, Odd};

use crate::error::{MtError, Result};

pub(crate) fn uint_from_be(bytes: &[u8], bits: u32) -> Result<BoxedUint> {
    BoxedUint::from_be_slice(bytes, bits)
        .map_err(|_| MtError::InvalidValue("inteiro grande excede a precisão".into()))
}

pub(crate) fn uint_to_be_padded(value: &BoxedUint, bytes_len: usize) -> Vec<u8> {
    let raw = value.to_be_bytes();
    if raw.len() == bytes_len {
        return raw.to_vec();
    }
    if raw.len() > bytes_len {
        return raw[raw.len() - bytes_len..].to_vec();
    }
    let mut out = vec![0u8; bytes_len - raw.len()];
    out.extend_from_slice(&raw);
    out
}

pub(crate) fn nonzero(value: &BoxedUint) -> Result<NonZero<BoxedUint>> {
    NonZero::new(value.clone())
        .into_option()
        .ok_or(MtError::InvalidPrime)
}

pub(crate) fn odd(value: &BoxedUint) -> Result<Odd<BoxedUint>> {
    value.to_odd().into_option().ok_or(MtError::InvalidPrime)
}

/// `base^exponent mod modulus`, todos big-endian. O módulo precisa ser ímpar
/// (válido para RSA e para os grupos DH/SRP do Telegram).
pub(crate) fn modpow_be(
    base: &[u8],
    exponent: &[u8],
    modulus: &[u8],
    bits: u32,
) -> Result<Vec<u8>> {
    let modulus_uint = uint_from_be(modulus, bits)?;
    let params = BoxedMontyParams::new_vartime(odd(&modulus_uint)?);
    let base_uint = uint_from_be(base, bits)?.rem(&nonzero(&modulus_uint)?);
    // A precisão do expoente é independente da do módulo: no SRP o expoente
    // (a + u*x) pode passar de 2048 bits.
    let exp_bits = (exponent.len() as u32).max(1) * 8;
    let exponent_uint = uint_from_be(exponent, exp_bits)?;
    let result = crypto_bigint::modular::BoxedMontyForm::new(base_uint, params)
        .pow(&exponent_uint)
        .retrieve();
    let bytes = usize::try_from(bits).unwrap_or(0).div_ceil(8);
    Ok(uint_to_be_padded(&result, bytes))
}

/// Compara `candidate < modulus` tratando ambos como inteiros big-endian.
pub(crate) fn be_lt(candidate: &[u8], modulus: &[u8]) -> bool {
    let candidate = trim_be(candidate);
    let modulus = trim_be(modulus);
    candidate.len() < modulus.len() || (candidate.len() == modulus.len() && candidate < modulus)
}

pub(crate) fn trim_be(bytes: &[u8]) -> &[u8] {
    let first_nonzero = bytes.iter().position(|b| *b != 0).unwrap_or(bytes.len());
    &bytes[first_nonzero..]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modpow_small_numbers() {
        // 4^13 mod 497 = 445
        let out = modpow_be(&[4], &[13], &[1, 241], 16).unwrap_or_default();
        assert_eq!(out, vec![1, 189]);
    }
}
