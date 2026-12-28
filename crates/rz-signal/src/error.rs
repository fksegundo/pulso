use thiserror::Error;

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum SignalError {
    #[error("falha criptográfica")]
    Crypto,
    #[error("assinatura inválida")]
    InvalidSignature,
    #[error("MAC inválido")]
    InvalidMac,
    #[error("chave ausente")]
    MissingKey,
    #[error("mensagem duplicada")]
    Duplicate,
    #[error("mensagem muito à frente da cadeia")]
    FutureMessage,
    #[error("versão não reconhecida: {0}")]
    Version(u8),
    #[error("codificação inválida: {0}")]
    Encoding(&'static str),
    #[error("texto cifrado inválido")]
    InvalidCiphertext,
    #[error("identidade mudou")]
    IdentityChanged,
    #[error("chave pública não canônica")]
    NonCanonicalKey,
    #[error("contador esgotado")]
    CounterExhausted,
}

pub type Result<T> = std::result::Result<T, SignalError>;
