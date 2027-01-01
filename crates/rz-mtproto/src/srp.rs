//! SRP 6a do Telegram para autenticação 2FA (sans-io).

use pbkdf2::pbkdf2_hmac;
use sha2::{Digest, Sha256};

use crate::bigint::{modpow_be, trim_be};
use crate::dh::validate_dh_prime;
use crate::error::{MtError, Result};

const SIZE_FOR_HASH: usize = 256;

/// Parâmetros extraídos de `account.password` + `passwordKdfAlgoSHA256SHA256PBKDF2...`.
#[derive(Clone, Debug)]
pub struct SrpParams {
    pub g: i32,
    pub p: Vec<u8>,
    pub salt1: Vec<u8>,
    pub salt2: Vec<u8>,
    pub srp_b: Vec<u8>,
    pub srp_id: i64,
    /// Seed adicional opcional enviado pelo servidor (`secure_random`).
    pub secure_random: Vec<u8>,
}

/// Resultado pronto para serializar em `inputCheckPasswordSRP`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CheckPasswordSrp {
    pub srp_id: i64,
    /// `g_a` big-endian, 256 bytes.
    pub a: Vec<u8>,
    pub m1: [u8; 32],
}

fn h(data: &[u8]) -> [u8; 32] {
    Sha256::digest(data).into()
}

fn sh(data: &[u8], salt: &[u8]) -> [u8; 32] {
    let mut input = Vec::with_capacity(salt.len() * 2 + data.len());
    input.extend_from_slice(salt);
    input.extend_from_slice(data);
    input.extend_from_slice(salt);
    h(&input)
}

/// `PH1(password, salt1, salt2) = SH(SH(password, salt1), salt2)`.
#[must_use]
pub fn ph1(password: &[u8], salt1: &[u8], salt2: &[u8]) -> [u8; 32] {
    let inner = sh(password, salt1);
    sh(&inner, salt2)
}

/// `PH2(password, salt1, salt2) = SH(pbkdf2(sha512, PH1, salt1, 100000)[64], salt2)`.
#[must_use]
pub fn ph2(password: &[u8], salt1: &[u8], salt2: &[u8]) -> [u8; 32] {
    let first = ph1(password, salt1, salt2);
    let mut derived = [0u8; 64];
    pbkdf2_hmac::<sha2::Sha512>(&first, salt1, 100_000, &mut derived);
    sh(&derived, salt2)
}

/// `x = PH2(...)` — o hash de senha usado como expoente inteiro.
#[must_use]
pub fn compute_hash(password: &[u8], salt1: &[u8], salt2: &[u8]) -> [u8; 32] {
    ph2(password, salt1, salt2)
}

fn pad256(be: &[u8]) -> Vec<u8> {
    let trimmed = trim_be(be);
    if trimmed.len() >= SIZE_FOR_HASH {
        return trimmed[trimmed.len() - SIZE_FOR_HASH..].to_vec();
    }
    let mut out = vec![0u8; SIZE_FOR_HASH - trimmed.len()];
    out.extend_from_slice(trimmed);
    out
}

fn bit_length(be: &[u8]) -> usize {
    let trimmed = trim_be(be);
    let Some(first) = trimmed.first() else {
        return 0;
    };
    (trimmed.len() - 1) * 8 + (8 - first.leading_zeros() as usize)
}

/// `isGoodModExpFirst` dos clientes de referência: o valor e sua distância
/// até `p` precisam ter pelo menos 1984 bits, e caber em 256 bytes.
fn is_good_modexp(value: &[u8], p: &[u8]) -> bool {
    let value_t = trim_be(value);
    if value_t.len() > 256 || value_t.iter().all(|b| *b == 0) {
        return false;
    }
    if bit_length(value_t) < 2048 - 64 {
        return false;
    }
    // diff = p - value, por subtração em bytes big-endian (p > value garantido pelo caller).
    let Some(diff) = be_sub(p, value) else {
        return false;
    };
    bit_length(&diff) >= 2048 - 64
}

/// Subtração de inteiros big-endian (`a - b`), exigindo `a >= b`.
fn be_sub(a: &[u8], b: &[u8]) -> Option<Vec<u8>> {
    let a = trim_be(a);
    let b = trim_be(b);
    if a.len() < b.len() || (a.len() == b.len() && a < b) {
        return None;
    }
    let len = a.len().max(1);
    let mut out = vec![0u8; len];
    let mut borrow = 0i16;
    let b_padded = {
        let mut padded = vec![0u8; len - b.len()];
        padded.extend_from_slice(b);
        padded
    };
    let a_padded = {
        let mut padded = vec![0u8; len - a.len()];
        padded.extend_from_slice(a);
        padded
    };
    for i in (0..len).rev() {
        let mut v = i16::from(a_padded[i]) - i16::from(b_padded[i]) - borrow;
        if v < 0 {
            v += 256;
            borrow = 1;
        } else {
            borrow = 0;
        }
        out[i] = v as u8;
    }
    if borrow != 0 {
        return None;
    }
    Some(trim_be(&out).to_vec())
}

/// Adição de inteiros big-endian de tamanho arbitrário.
fn be_add(a: &[u8], b: &[u8]) -> Vec<u8> {
    let len = a.len().max(b.len()) + 1;
    let mut out = vec![0u8; len];
    let mut carry = 0u16;
    for i in (0..len).rev() {
        let av = a
            .len()
            .checked_sub(len - i)
            .and_then(|idx| a.get(idx))
            .copied()
            .unwrap_or(0);
        let bv = b
            .len()
            .checked_sub(len - i)
            .and_then(|idx| b.get(idx))
            .copied()
            .unwrap_or(0);
        let sum = u16::from(av) + u16::from(bv) + carry;
        out[i] = sum as u8;
        carry = sum >> 8;
    }
    trim_be(&out).to_vec()
}

/// Multiplicação escolar de inteiros big-endian.
fn be_mul(a: &[u8], b: &[u8]) -> Vec<u8> {
    let a = trim_be(a);
    let b = trim_be(b);
    if a.is_empty() || b.is_empty() {
        return Vec::new();
    }
    let mut out = vec![0u8; a.len() + b.len()];
    for (ia, av) in a.iter().enumerate().rev() {
        let mut carry = 0u16;
        for (ib, bv) in b.iter().enumerate().rev() {
            let pos = ia + ib + 1;
            let acc = u16::from(out[pos]) + u16::from(*av) * u16::from(*bv) + carry;
            out[pos] = acc as u8;
            carry = acc >> 8;
        }
        let mut pos = ia;
        while carry > 0 {
            let acc = u16::from(out[pos]) + carry;
            out[pos] = acc as u8;
            carry = acc >> 8;
            if pos == 0 {
                break;
            }
            pos -= 1;
        }
    }
    trim_be(&out).to_vec()
}

fn random_a(secure_random: &[u8]) -> Result<Vec<u8>> {
    let mut bytes = [0u8; 256];
    getrandom::fill(&mut bytes).map_err(|_| MtError::Rng)?;
    if !secure_random.is_empty() {
        // Mistura o seed do servidor como entropia adicional.
        let mix = h(secure_random);
        for (i, b) in bytes.iter_mut().enumerate() {
            *b ^= mix[i % 32];
        }
    }
    Ok(bytes.to_vec())
}

/// Fluxo completo do cliente SRP: gera `inputCheckPasswordSRP`.
///
/// `a_secret`, quando fornecido (testes), substitui o aleatório — precisa ter
/// 256 bytes e produzir `g_a` válido.
#[allow(clippy::many_single_char_names)] // p, g, x, k, v, u, t: nomenclatura do protocolo SRP 6a na documentação oficial
pub fn compute_check(
    params: &SrpParams,
    password: &[u8],
    a_secret: Option<&[u8; 256]>,
) -> Result<CheckPasswordSrp> {
    validate_dh_prime(params.g, &params.p).map_err(|_| MtError::InvalidSrp("p/g inválidos"))?;
    let p = trim_be(&params.p);
    if trim_be(&params.srp_b).len() < 2 || !crate::bigint::be_lt(&params.srp_b, p) {
        return Err(MtError::InvalidSrp("srp_B fora da faixa"));
    }

    let x = compute_hash(password, &params.salt1, &params.salt2);
    let g_bytes = {
        let g = params.g as u32;
        g.to_be_bytes().to_vec()
    };
    let p_for_hash = pad256(&params.p);
    let g_for_hash = pad256(&g_bytes);
    let b_for_hash = pad256(&params.srp_b);

    // k = H(p | g) como inteiro; k_v = (k * v) mod p, com v = g^x mod p.
    let mut k_input = Vec::with_capacity(512);
    k_input.extend_from_slice(&p_for_hash);
    k_input.extend_from_slice(&g_for_hash);
    let k = h(&k_input);
    let v = modpow_be(&g_bytes, &x, p, 2048)?;
    // k_v = (k * v) mod p: multiplicação inteira + redução via crypto-bigint.
    let k_v = {
        let product = be_mul(&k, &v);
        be_rem(&product, p).ok_or(MtError::InvalidSrp("redução k_v"))?
    };

    // Geração de `a` até que g_a e u sejam válidos.
    let mut attempts = 0;
    loop {
        attempts += 1;
        if attempts > 256 {
            return Err(MtError::InvalidSrp("não foi possível gerar g_a válido"));
        }
        let a_bytes: [u8; 256] = match a_secret {
            Some(fixed) => *fixed,
            None => random_a(&params.secure_random)?
                .try_into()
                .map_err(|_| MtError::Rng)?,
        };
        let g_a = modpow_be(&g_bytes, &a_bytes, p, 2048)?;
        if !is_good_modexp(&g_a, p) {
            if a_secret.is_some() {
                return Err(MtError::InvalidSrp("g_a fixo inválido"));
            }
            continue;
        }
        let a_for_hash = pad256(&g_a);
        let mut u_input = Vec::with_capacity(512);
        u_input.extend_from_slice(&a_for_hash);
        u_input.extend_from_slice(&b_for_hash);
        let u = h(&u_input);
        if u.iter().all(|b| *b == 0) {
            if a_secret.is_some() {
                return Err(MtError::InvalidSrp("u zero"));
            }
            continue;
        }

        // t = (g_b - k_v) mod p
        let t = if let Some(t) = be_sub(&b_for_hash, &k_v) {
            t
        } else {
            // negativo: soma p
            let diff = be_sub(&k_v, &b_for_hash).unwrap_or_default();
            be_sub(p, &diff).ok_or(MtError::InvalidSrp("t negativo"))?
        };
        if !is_good_modexp(&t, p) {
            return Err(MtError::InvalidSrp("g_b - k_v inválido"));
        }

        // expoente = a + u*x (inteiros, sem redução)
        let ux = be_mul(&u, &x);
        let exponent = be_add(&a_bytes, &ux);
        let s_a = modpow_be(&t, &exponent, p, 2048)?;
        let k_a = h(&pad256(&s_a));

        // M1 = H(H(p) xor H(g) | H(salt1) | H(salt2) | g_a | g_b | k_a)
        let hp = h(&p_for_hash);
        let hg = h(&g_for_hash);
        let mut xorred = [0u8; 32];
        for i in 0..32 {
            xorred[i] = hp[i] ^ hg[i];
        }
        let mut m1_input = Vec::with_capacity(32 * 4 + 512);
        m1_input.extend_from_slice(&xorred);
        m1_input.extend_from_slice(&h(&params.salt1));
        m1_input.extend_from_slice(&h(&params.salt2));
        m1_input.extend_from_slice(&a_for_hash);
        m1_input.extend_from_slice(&b_for_hash);
        m1_input.extend_from_slice(&k_a);
        let m1 = h(&m1_input);

        return Ok(CheckPasswordSrp {
            srp_id: params.srp_id,
            a: a_for_hash,
            m1,
        });
    }
}

/// Resto de divisão de inteiros big-endian usando crypto-bigint.
fn be_rem(value: &[u8], modulus: &[u8]) -> Option<Vec<u8>> {
    let bits = (modulus.len() as u32) * 8;
    let value_bits = (value.len() as u32).max(1) * 8;
    let width = bits.max(value_bits);
    let value = crate::bigint::uint_from_be(value, width).ok()?;
    let modulus = crate::bigint::uint_from_be(modulus, width).ok()?;
    let nonzero = crate::bigint::nonzero(&modulus).ok()?;
    let rem = value.rem(&nonzero);
    Some(
        trim_be(&crate::bigint::uint_to_be_padded(
            &rem,
            (width / 8) as usize,
        ))
        .to_vec(),
    )
}

/// Verificador `v = g^x mod p` (usado ao definir nova senha 2FA).
pub fn compute_verifier(
    g: i32,
    p: &[u8],
    password: &[u8],
    salt1: &[u8],
    salt2: &[u8],
) -> Result<Vec<u8>> {
    validate_dh_prime(g, p).map_err(|_| MtError::InvalidSrp("p/g inválidos"))?;
    let x = compute_hash(password, salt1, salt2);
    let g_bytes = (g as u32).to_be_bytes().to_vec();
    let v = modpow_be(&g_bytes, &x, trim_be(p), 2048)?;
    Ok(pad256(&v))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn byte_arithmetic() {
        assert_eq!(be_add(&[0xff], &[0x01]), vec![1, 0]);
        assert_eq!(be_mul(&[0x10], &[0x10]), vec![1, 0]);
        assert_eq!(be_sub(&[1, 0], &[1]), Some(vec![0xff]));
        assert_eq!(be_sub(&[1], &[2]), None);
    }

    #[test]
    fn ph2_is_deterministic() {
        let a = ph2(b"senha", b"salt1", b"salt2");
        let b = ph2(b"senha", b"salt1", b"salt2");
        assert_eq!(a, b);
        assert_ne!(a, ph2(b"outra", b"salt1", b"salt2"));
    }

    #[test]
    fn srp_computation_runs_with_known_prime() {
        let params = SrpParams {
            g: 2,
            p: crate::dh::known_dh_prime(),
            salt1: b"salt-one".to_vec(),
            salt2: b"salt-two-longer".to_vec(),
            // g_b qualquer dentro da faixa para exercitar o caminho;
            // não valida contra um servidor real, apenas exercita a matemática.
            srp_b: {
                let mut b = crate::dh::known_dh_prime();
                b[0] = 0x63; // ~p/2: dentro da faixa e com bit length alto
                b
            },
            srp_id: 42,
            secure_random: vec![7u8; 32],
        };
        let out = compute_check(&params, b"minha-senha", None).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(out.srp_id, 42);
        assert_eq!(out.a.len(), 256);
    }
}
