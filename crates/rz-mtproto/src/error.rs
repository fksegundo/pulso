//! Erros do núcleo `MTProto`.

use thiserror::Error;

#[derive(Debug, Error)]
pub enum MtError {
    #[error("TL: {0}")]
    Tl(#[from] rz_tl::TlError),
    #[error("tamanho inválido: {0}")]
    InvalidLength(&'static str),
    #[error("valor inválido: {0}")]
    InvalidValue(String),
    #[error("chave pública RSA desconhecida para fingerprint {0:016x}")]
    UnknownRsaFingerprint(i64),
    #[error("falha na fatoração de pq")]
    PqFactorization,
    #[error("parâmetros Diffie-Hellman inválidos: {0}")]
    InvalidDh(&'static str),
    #[error("resposta DH inesperada: {0}")]
    DhRejected(String),
    #[error("msg_key não confere")]
    MsgKeyMismatch,
    #[error("auth_key_id inesperado")]
    AuthKeyIdMismatch,
    #[error("mensagem MTProto malformada: {0}")]
    MalformedMessage(&'static str),
    #[error("pacote de transporte malformado: {0}")]
    MalformedTransport(&'static str),
    #[error("número primo inválido para SRP/DH")]
    InvalidPrime,
    #[error("SRP inválido: {0}")]
    InvalidSrp(&'static str),
    #[error("RNG do sistema falhou")]
    Rng,
}

pub type Result<T> = std::result::Result<T, MtError>;
