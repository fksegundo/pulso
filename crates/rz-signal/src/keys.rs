//! Chaves curve25519 e assinaturas `XEdDSA`.
//!
//! Implementação `XEdDSA` escrita para o Rustzap sobre `curve25519-dalek`,
//! seguindo a especificação pública da Signal e usando como referência de
//! comportamento a implementação MIT do projeto whatsapp-rust.

use curve25519_dalek::edwards::EdwardsPoint;
use curve25519_dalek::montgomery::MontgomeryPoint;
use curve25519_dalek::scalar::Scalar;
use sha2::{Digest, Sha512};
use subtle::{Choice, ConditionallySelectable, ConstantTimeEq};
use zeroize::{Zeroize, Zeroizing};

use crate::error::{Result, SignalError};

/// Par de chaves curve25519 (32 bytes privados aleatórios; público X25519).
#[derive(Clone)]
pub struct KeyPair {
    pub public: [u8; 32],
    pub private: [u8; 32],
}

impl Drop for KeyPair {
    fn drop(&mut self) {
        self.private.zeroize();
    }
}

impl core::fmt::Debug for KeyPair {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("KeyPair")
            .field("public", &self.public)
            .finish_non_exhaustive()
    }
}

impl KeyPair {
    pub fn generate() -> Self {
        let mut private = [0u8; 32];
        crate::random_bytes(&mut private);
        Self::from_private(private)
    }

    pub fn from_private(private: [u8; 32]) -> Self {
        let secret = x25519_dalek::StaticSecret::from(private);
        let public = x25519_dalek::PublicKey::from(&secret);
        Self {
            public: public.to_bytes(),
            private,
        }
    }
}

/// X25519: gera o público a partir do privado (com clamping).
pub fn public_key(private: &[u8; 32]) -> [u8; 32] {
    let secret = x25519_dalek::StaticSecret::from(*private);
    x25519_dalek::PublicKey::from(&secret).to_bytes()
}

/// X25519 DH. Rejeita segredo compartilhado todo-zero (ponto de ordem baixa).
pub fn agreement(private: &[u8; 32], public: &[u8; 32]) -> Result<[u8; 32]> {
    let secret = x25519_dalek::StaticSecret::from(*private);
    let peer = x25519_dalek::PublicKey::from(*public);
    let shared = secret.diffie_hellman(&peer).to_bytes();
    if bool::from(shared.ct_eq(&[0; 32])) {
        return Err(SignalError::Crypto);
    }
    Ok(shared)
}

/// Escalar Ed25519 a partir da chave privada curve25519 com clamping X25519.
fn clamped_scalar(private: &[u8; 32]) -> Scalar {
    let mut clamped = Zeroizing::new(*private);
    clamped[0] &= 0xf8;
    clamped[31] = (clamped[31] & 127) | 64;
    Scalar::from_bytes_mod_order(*clamped)
}

fn scalar_hash(parts: &[&[u8]]) -> Scalar {
    let mut hash = Sha512::new();
    for part in parts {
        hash.update(part);
    }
    let digest = Zeroizing::new(<[u8; 64]>::from(hash.finalize()));
    Scalar::from_bytes_mod_order_wide(&digest)
}

/// Assinatura `XEdDSA` da mensagem com a chave privada.
///
/// O bit de sinal de x do ponto público é normalizado para 0, como a
/// especificação exige: se o ponto tiver sinal 1, usa-se o escalar negado.
pub fn xeddsa_sign(private: &[u8; 32], message: &[u8], randomness: &[u8; 64]) -> [u8; 64] {
    let scalar = Zeroizing::new(clamped_scalar(private));
    let mut public = EdwardsPoint::mul_base(&scalar).compress().to_bytes();
    let sign = Choice::from(public[31] >> 7);
    let a = Zeroizing::new(Scalar::conditional_select(&scalar, &(-*scalar), sign));
    public[31] &= 127;

    // r = H(domínio || a || M || Z), com domínio = 0xFE seguido de 31×0xFF.
    let mut domain = [0xFFu8; 32];
    domain[0] = 0xFE;
    let r = Zeroizing::new(scalar_hash(&[&domain, a.as_bytes(), message, randomness]));
    let r_point = EdwardsPoint::mul_base(&r).compress().to_bytes();

    // h = H(R || A || M); s = r + h·a
    let h = scalar_hash(&[&r_point, &public, message]);
    let s = *r + h * *a;

    let mut signature = [0u8; 64];
    signature[..32].copy_from_slice(&r_point);
    signature[32..].copy_from_slice(s.as_bytes());
    signature
}

/// Verificação `XEdDSA`. A chave pública é o montgomery u; a conversão usa o
/// bit de sinal transportado no byte superior da assinatura.
pub fn xeddsa_verify(public: &[u8; 32], message: &[u8], signature: &[u8; 64]) -> Result<()> {
    let point = MontgomeryPoint(*public)
        .to_edwards(signature[63] >> 7)
        .ok_or(SignalError::InvalidSignature)?;
    if point.is_small_order() {
        return Err(SignalError::InvalidSignature);
    }

    let r_bytes: &[u8; 32] = signature[..32]
        .try_into()
        .map_err(|_| SignalError::InvalidSignature)?;
    // s precisa ser canônico (< l). O bit superior do byte 63 transporta o
    // sinal de x usado na conversão da chave, não faz parte de s.
    let mut s_bytes = [0u8; 32];
    s_bytes.copy_from_slice(&signature[32..]);
    s_bytes[31] &= 127;
    let s = Option::<Scalar>::from(Scalar::from_canonical_bytes(s_bytes))
        .ok_or(SignalError::InvalidSignature)?;

    let encoding = point.compress().to_bytes();
    let h = scalar_hash(&[r_bytes, &encoding, message]);
    // R' = s·B - h·A deve ser igual a R.
    let r_prime = EdwardsPoint::vartime_double_scalar_mul_basepoint(&(-h), &point, &s).compress();
    if bool::from(r_prime.as_bytes().ct_eq(r_bytes)) {
        Ok(())
    } else {
        Err(SignalError::InvalidSignature)
    }
}

/// Chave pública com o prefixo de tipo Djb (0x05) usado pelo protocolo.
pub fn tagged_key(public: &[u8; 32]) -> [u8; 33] {
    let mut out = [5u8; 33];
    out[1..].copy_from_slice(public);
    out
}

/// Aceita chave pública com ou sem o prefixo 0x05.
pub fn decode_public(bytes: &[u8]) -> Result<[u8; 32]> {
    match bytes {
        [5, rest @ ..] if rest.len() == 32 => rest
            .try_into()
            .map_err(|_| SignalError::Encoding("chave pública")),
        raw if raw.len() == 32 => raw
            .try_into()
            .map_err(|_| SignalError::Encoding("chave pública")),
        _ => Err(SignalError::Encoding("chave pública inválida")),
    }
}

/// Verifica se um montgomery u é canônico e de ordem prima (não degenerado).
pub fn is_canonical_public_key(public: &[u8; 32]) -> bool {
    let point = MontgomeryPoint(*public);
    point
        .to_edwards(0)
        .is_some_and(|ed| !ed.is_small_order() && ed.is_torsion_free())
}

#[cfg(test)]
mod tests {
    // testes podem panicar — unwrap/expect são a forma idiomática de falhar
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    #[test]
    fn assina_e_verifica() {
        let kp = KeyPair::generate();
        let mut randomness = [0u8; 64];
        crate::random_bytes(&mut randomness);
        let msg = b"mensagem de teste rustzap";
        let sig = xeddsa_sign(&kp.private, msg, &randomness);
        xeddsa_verify(&kp.public, msg, &sig).unwrap();
    }

    #[test]
    fn verifica_rejeita_mensagem_errada() {
        let kp = KeyPair::generate();
        let mut randomness = [7u8; 64];
        crate::random_bytes(&mut randomness);
        let sig = xeddsa_sign(&kp.private, b"certo", &randomness);
        assert!(xeddsa_verify(&kp.public, b"errado", &sig).is_err());
    }

    #[test]
    fn assinatura_consistente_em_varias_chaves() {
        // cobre os dois ramos do bit de sinal
        for _ in 0..32 {
            let kp = KeyPair::generate();
            let randomness = [42u8; 64];
            let sig = xeddsa_sign(&kp.private, b"teste", &randomness);
            xeddsa_verify(&kp.public, b"teste", &sig).unwrap();
        }
    }

    #[test]
    fn dh_concorda() {
        let a = KeyPair::generate();
        let b = KeyPair::generate();
        let sa = agreement(&a.private, &b.public).unwrap();
        let sb = agreement(&b.private, &a.public).unwrap();
        assert_eq!(sa, sb);
    }
}
