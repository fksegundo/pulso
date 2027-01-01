//! Diffie-Hellman 2048-bit e fatoração PQ do handshake `MTProto`.

use sha1::{Digest, Sha1};
use subtle::ConstantTimeEq;
use zeroize::Zeroizing;

use crate::bigint::{modpow_be, odd, trim_be, uint_from_be};
use crate::error::{MtError, Result};
use crate::ige;

/// Primo DH atualmente publicado/documentado pelo Telegram (big-endian).
pub const KNOWN_DH_PRIME_HEX: &str = concat!(
    "C71CAEB9C6B1C9048E6C522F70F13F73980D40238E3E21C14934D037563D930F",
    "48198A0AA7C14058229493D22530F4DBFA336F6E0AC925139543AED44CCE7C37",
    "20FD51F69458705AC68CD4FE6B6B13ABDC9746512969328454F18FAF8C595F64",
    "2477FE96BB2A941D5BCD1D4AC8CC49880708FA9B378E3C4F3A9060BEE67CF9A4",
    "A4A695811051907E162753B56B0F6B410DBA74D8A84B2A14B3144E0EF1284754",
    "FD17ED950D5965B4B9DD46582DB1178D169C6BC465B0D6FF9CA3928FEF5B9AE4",
    "E418FC15E83EBEA0F87FA9FF5EED70050DED2849F47BF959D956850CE929851F",
    "0D8115F635B105EE2E4E15D04B2454BF6F4FADF034B10403119CD8E3B92FCC5B"
);

fn hex_decode(text: &str) -> Vec<u8> {
    (0..text.len())
        .step_by(2)
        .filter_map(|i| u8::from_str_radix(&text[i..i + 2], 16).ok())
        .collect()
}

#[must_use]
pub fn known_dh_prime() -> Vec<u8> {
    hex_decode(KNOWN_DH_PRIME_HEX)
}

/// Fatora `pq` (big-endian, normalmente 64 bits) em `(p, q)` com `p < q`.
pub fn factor_pq(pq_bytes: &[u8]) -> Result<(Vec<u8>, Vec<u8>)> {
    let pq = be_to_u64(pq_bytes).ok_or(MtError::PqFactorization)?;
    if pq < 4 || pq % 2 == 0 {
        return Err(MtError::PqFactorization);
    }
    let factor = pollard_brent(pq).ok_or(MtError::PqFactorization)?;
    let other = pq / factor;
    if factor == 1 || other == 1 || factor == other || !is_prime_u64(factor) || !is_prime_u64(other)
    {
        return Err(MtError::PqFactorization);
    }
    let (p, q) = if factor < other {
        (factor, other)
    } else {
        (other, factor)
    };
    Ok((minimal_be_u64(p), minimal_be_u64(q)))
}

fn be_to_u64(bytes: &[u8]) -> Option<u64> {
    let bytes = trim_be(bytes);
    if bytes.len() > 8 {
        return None;
    }
    let mut out = [0u8; 8];
    out[8 - bytes.len()..].copy_from_slice(bytes);
    Some(u64::from_be_bytes(out))
}

fn minimal_be_u64(value: u64) -> Vec<u8> {
    let bytes = value.to_be_bytes();
    trim_be(&bytes).to_vec()
}

fn mul_mod_u64(a: u64, b: u64, modulus: u64) -> u64 {
    ((u128::from(a) * u128::from(b)) % u128::from(modulus)) as u64
}

fn pow_mod_u64(mut base: u64, mut exponent: u64, modulus: u64) -> u64 {
    let mut result = 1u64;
    while exponent != 0 {
        if exponent & 1 != 0 {
            result = mul_mod_u64(result, base, modulus);
        }
        base = mul_mod_u64(base, base, modulus);
        exponent >>= 1;
    }
    result
}

fn is_prime_u64(n: u64) -> bool {
    if n < 2 {
        return false;
    }
    for small in [2u64, 3, 5, 7, 11, 13, 17, 19, 23, 29, 31, 37] {
        if n == small {
            return true;
        }
        if n.is_multiple_of(small) {
            return false;
        }
    }
    let mut d = n - 1;
    let mut s = 0u32;
    while d % 2 == 0 {
        d /= 2;
        s += 1;
    }
    // Bases determinísticas para todos os inteiros < 2^64.
    for a in [2u64, 325, 9375, 28178, 450_775, 9_780_504, 1_795_265_022] {
        if a % n == 0 {
            continue;
        }
        let mut x = pow_mod_u64(a % n, d, n);
        if x == 1 || x == n - 1 {
            continue;
        }
        let mut witness = true;
        for _ in 1..s {
            x = mul_mod_u64(x, x, n);
            if x == n - 1 {
                witness = false;
                break;
            }
        }
        if witness {
            return false;
        }
    }
    true
}

#[allow(clippy::many_single_char_names)] // x, y, c, d: nomenclatura clássica do algoritmo de Pollard-Brent
fn pollard_brent(n: u64) -> Option<u64> {
    if n % 2 == 0 {
        return Some(2);
    }
    let mut seed_bytes = [0u8; 8];
    getrandom::fill(&mut seed_bytes)
        .map_err(|_| MtError::Rng)
        .ok()?;
    let mut seed = u64::from_be_bytes(seed_bytes);
    for attempt in 0..64u64 {
        seed = seed.wrapping_add(attempt).wrapping_add(1);
        let mut x = seed % (n - 1) + 1;
        let mut y = x;
        let c = (seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) % (n - 1)) + 1;
        let mut d = 1u64;
        while d == 1 {
            x = (mul_mod_u64(x, x, n) + c) % n;
            y = (mul_mod_u64(y, y, n) + c) % n;
            y = (mul_mod_u64(y, y, n) + c) % n;
            d = gcd_u64(x.abs_diff(y), n);
            if d == n {
                break;
            }
        }
        if d > 1 && d < n {
            return Some(d);
        }
    }
    None
}

fn gcd_u64(mut a: u64, mut b: u64) -> u64 {
    while b != 0 {
        let r = a % b;
        a = b;
        b = r;
    }
    a
}

/// Derivação temporária do handshake (`tmp_aes_key`, `tmp_aes_iv`).
#[must_use]
pub fn tmp_aes_key_iv(new_nonce: &[u8; 32], server_nonce: &[u8; 16]) -> ([u8; 32], [u8; 32]) {
    let mut ns = Vec::with_capacity(48);
    ns.extend_from_slice(new_nonce);
    ns.extend_from_slice(server_nonce);
    let hash_ns = Sha1::digest(&ns);

    let mut sn = Vec::with_capacity(48);
    sn.extend_from_slice(server_nonce);
    sn.extend_from_slice(new_nonce);
    let hash_sn = Sha1::digest(&sn);

    let mut nn = Vec::with_capacity(64);
    nn.extend_from_slice(new_nonce);
    nn.extend_from_slice(new_nonce);
    let hash_nn = Sha1::digest(&nn);

    let mut key = [0u8; 32];
    key[..20].copy_from_slice(&hash_ns);
    key[20..].copy_from_slice(&hash_sn[..12]);

    let mut iv = [0u8; 32];
    iv[..8].copy_from_slice(&hash_sn[12..20]);
    iv[8..28].copy_from_slice(&hash_nn);
    iv[28..].copy_from_slice(&new_nonce[..4]);
    (key, iv)
}

/// Decifra `server_DH_inner_data`, validando o SHA1 interno.
pub fn decrypt_answer_with_hash(
    encrypted: &[u8],
    new_nonce: &[u8; 32],
    server_nonce: &[u8; 16],
) -> Result<Vec<u8>> {
    let (key, iv) = tmp_aes_key_iv(new_nonce, server_nonce);
    let plain = ige::decrypt(encrypted, &key, &iv)?;
    if plain.len() < 20 + 4 {
        return Err(MtError::InvalidLength("server_DH_inner_data"));
    }
    // O comprimento exato depende dos campos bytes variáveis; quem decodifica
    // TL valida o fim lógico. Aqui removemos padding procurando o hash correto:
    // primeiro tentamos todos os alinhamentos de 0..15 bytes no fim.
    for padding in 0..16usize {
        if plain.len() < padding + 20 {
            continue;
        }
        let end = plain.len() - padding;
        if end < 20 {
            continue;
        }
        let (hash, answer) = plain[..end].split_at(20);
        if bool::from(Sha1::digest(answer).as_slice().ct_eq(hash)) {
            return Ok(answer.to_vec());
        }
    }
    Err(MtError::InvalidValue(
        "SHA1 de server_DH_inner_data não confere".into(),
    ))
}

/// Cifra `client_DH_inner_data` no formato `SHA1(data)+data+padding`.
pub fn encrypt_data_with_hash(
    data: &[u8],
    new_nonce: &[u8; 32],
    server_nonce: &[u8; 16],
    random_padding: &[u8],
) -> Result<Vec<u8>> {
    let mut plain = Vec::with_capacity(20 + data.len() + 15);
    plain.extend_from_slice(&Sha1::digest(data));
    plain.extend_from_slice(data);
    let padding_len = (16 - plain.len() % 16) % 16;
    if random_padding.len() < padding_len {
        return Err(MtError::InvalidLength("padding aleatório"));
    }
    plain.extend_from_slice(&random_padding[..padding_len]);
    let (key, iv) = tmp_aes_key_iv(new_nonce, server_nonce);
    ige::encrypt(&plain, &key, &iv)
}

/// Validação estrutural e de grupo do par `(g, dh_prime)`.
pub fn validate_dh_prime(g: i32, dh_prime: &[u8]) -> Result<()> {
    let prime = trim_be(dh_prime);
    if prime.len() != 256 || prime[0] & 0x80 == 0 || prime[255] & 1 == 0 {
        return Err(MtError::InvalidDh(
            "dh_prime não é primo ímpar de 2048 bits",
        ));
    }
    if !(2..=7).contains(&g) {
        return Err(MtError::InvalidDh("g fora da faixa 2..7"));
    }
    // O par documentado muda raramente e é aceito diretamente. Para qualquer
    // outro primo fazemos verificações modulares exigidas pela lei de
    // reciprocidade quadrática; a prova completa de primalidade é custosa e
    // fica a cargo da rotação rara/pinning acima.
    if prime == known_dh_prime() {
        return Ok(());
    }
    let last = u64::from(prime[255]);
    let small_mod = |m: u64| -> u64 {
        prime
            .iter()
            .fold(0u64, |acc, b| (acc * 256 + u64::from(*b)) % m)
    };
    let ok = match g {
        2 => small_mod(8) == 7,
        3 => small_mod(3) == 2,
        4 => true,
        5 => matches!(small_mod(5), 1 | 4),
        6 => matches!(small_mod(24), 19 | 23),
        7 => matches!(small_mod(7), 3 | 5 | 6),
        _ => false,
    };
    if !ok || last % 2 == 0 {
        return Err(MtError::InvalidDh("g não gera o subgrupo esperado"));
    }
    // Verifica primalidade segura: p primo e (p - 1) / 2 primo (Miller-Rabin).
    let p_uint = uint_from_be(prime, 2048)?;
    let Some(q_uint) = p_uint.shr_vartime(1) else {
        return Err(MtError::InvalidDh("dh_prime inválido"));
    };
    if !is_probable_prime_big(&p_uint)? || !is_probable_prime_big(&q_uint)? {
        return Err(MtError::InvalidDh("dh_prime não é primo seguro"));
    }
    Ok(())
}

/// Teste probabilístico de Miller-Rabin para inteiros grandes ímpares (> 3).
fn is_probable_prime_big(n: &crypto_bigint::BoxedUint) -> Result<bool> {
    use crypto_bigint::modular::{BoxedMontyForm, BoxedMontyParams};
    use crypto_bigint::BoxedUint;

    const WITNESSES: &[u8] = &[2, 3, 5, 7, 11, 13, 17, 19, 23, 29, 31, 37];

    let bits = n.bits_precision();
    let one = BoxedUint::one_with_precision(bits);
    if *n <= one {
        return Ok(false);
    }
    let Ok(n_odd) = odd(n) else {
        return Ok(false);
    };
    let n_minus_1 = n.wrapping_sub(&one);
    let s = n_minus_1.trailing_zeros();
    if s == 0 {
        return Ok(false);
    }
    let Some(d) = n_minus_1.shr_vartime(s) else {
        return Ok(false);
    };
    let params = BoxedMontyParams::new_vartime(n_odd);
    let mont_one = BoxedMontyForm::new(one, params.clone());
    let mont_n_minus_1 = BoxedMontyForm::new(n_minus_1, params.clone());

    for &w in WITNESSES {
        let base = uint_from_be(&[w], bits)?;
        let mut x = BoxedMontyForm::new(base, params.clone()).pow(&d);
        if x == mont_one || x == mont_n_minus_1 {
            continue;
        }
        let mut composite = true;
        for _ in 1..s {
            x = x.square();
            if x == mont_n_minus_1 {
                composite = false;
                break;
            }
        }
        if composite {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Valida os limites recomendados para `g_a`/`g_b`.
pub fn validate_dh_public(value: &[u8], dh_prime: &[u8]) -> Result<()> {
    let value_t = trim_be(value);
    let prime_t = trim_be(dh_prime);
    if value_t.len() < 2 || value_t.iter().all(|b| *b == 0) {
        return Err(MtError::InvalidDh("valor público muito pequeno"));
    }
    if value_t == [1] {
        return Err(MtError::InvalidDh("valor público igual a 1"));
    }
    let value = uint_from_be(value_t, 2048)?;
    let prime = uint_from_be(prime_t, 2048)?;
    if value >= prime {
        return Err(MtError::InvalidDh("valor público >= dh_prime"));
    }
    // Recomendação Telegram: 2^(2048-64) < x < dh_prime - 2^(2048-64).
    let lower = crypto_bigint::BoxedUint::one_with_precision(2048).wrapping_shl(2048 - 64);
    if prime <= lower {
        return Err(MtError::InvalidDh("dh_prime menor que 2^1984"));
    }
    if value <= lower {
        return Err(MtError::InvalidDh("valor público abaixo ou igual a 2^1984"));
    }
    let upper = prime.wrapping_sub(&lower);
    if value >= upper {
        return Err(MtError::InvalidDh("valor público perto demais de dh_prime"));
    }
    Ok(())
}

/// Calcula `base^exponent mod dh_prime` e devolve exatamente 256 bytes big-endian.
pub fn dh_modpow(base: &[u8], exponent: &[u8], dh_prime: &[u8]) -> Result<Vec<u8>> {
    modpow_be(base, exponent, dh_prime, 2048)
}

/// Hash auxiliar de chave: 64 bits superiores do SHA1(`auth_key`).
#[must_use]
pub fn auth_key_aux_hash(auth_key: &[u8; 256]) -> [u8; 8] {
    let digest = Sha1::digest(auth_key);
    let mut out = [0u8; 8];
    out.copy_from_slice(&digest[..8]);
    out
}

/// `auth_key_id`: 64 bits inferiores do SHA1(`auth_key`), interpretados little-endian no wire.
#[must_use]
pub fn auth_key_id(auth_key: &[u8; 256]) -> i64 {
    let digest = Sha1::digest(auth_key);
    i64::from_le_bytes([
        digest[12], digest[13], digest[14], digest[15], digest[16], digest[17], digest[18],
        digest[19],
    ])
}

/// `new_nonce_hashN` usado em `dh_gen_ok`/retry/fail.
#[must_use]
pub fn new_nonce_hash(new_nonce: &[u8; 32], kind: u8, auth_key: &[u8; 256]) -> [u8; 16] {
    let mut data = Vec::with_capacity(32 + 1 + 8);
    data.extend_from_slice(new_nonce);
    data.push(kind);
    data.extend_from_slice(&auth_key_aux_hash(auth_key));
    let digest = Sha1::digest(&data);
    let mut out = [0u8; 16];
    out.copy_from_slice(&digest[4..20]);
    out
}

/// Sal inicial da sessão: primeiros 8 bytes de `new_nonce` XOR `server_nonce`.
#[must_use]
pub fn initial_server_salt(new_nonce: &[u8; 32], server_nonce: &[u8; 16]) -> i64 {
    let mut out = [0u8; 8];
    for i in 0..8 {
        out[i] = new_nonce[i] ^ server_nonce[i];
    }
    i64::from_le_bytes(out)
}

/// Auth key com zeroização ao sair de escopo.
pub type AuthKey = Zeroizing<[u8; 256]>;

/// Converte bytes grandes para array de auth key exigindo 256 bytes.
pub fn auth_key_from_bytes(bytes: &[u8]) -> Result<AuthKey> {
    let arr: [u8; 256] = bytes
        .try_into()
        .map_err(|_| MtError::InvalidLength("auth_key deve ter 256 bytes"))?;
    Ok(Zeroizing::new(arr))
}

/// Calcula `auth_key = g_a^b mod dh_prime`.
pub fn compute_auth_key(g_a: &[u8], b: &[u8; 256], dh_prime: &[u8]) -> Result<AuthKey> {
    let bytes = dh_modpow(g_a, b, dh_prime)?;
    auth_key_from_bytes(&bytes)
}

/// Serializa inteiro DH sem zeros à esquerda (formato `string` TL).
#[must_use]
pub fn minimal_be(bytes: &[u8]) -> Vec<u8> {
    trim_be(bytes).to_vec()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn factors_semiprime() {
        // 863×991 = 855233
        let pq = 855_233u64.to_be_bytes();
        let (p, q) = factor_pq(&pq).unwrap_or_default();
        assert_eq!(be_to_u64(&p), Some(863));
        assert_eq!(be_to_u64(&q), Some(991));
    }

    #[test]
    fn validates_documented_prime() {
        assert!(validate_dh_prime(2, &known_dh_prime()).is_ok());
    }

    #[test]
    fn dh_key_agreement_small_group() {
        // grupo pequeno só para exercitar modpow: 4^13 mod 497
        let out = modpow_be(&[4], &[13], &[1, 241], 16).unwrap_or_default();
        assert_eq!(out, vec![1, 189]);
    }
}
