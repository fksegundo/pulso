//! Erros do codec TL.

use thiserror::Error;

/// Erro de codificação/decodificação TL.
#[derive(Debug, Error)]
pub enum TlError {
    #[error("fim inesperado do buffer (precisa de {needed} bytes, restam {remaining})")]
    UnexpectedEof { needed: usize, remaining: usize },
    #[error("string/bytes TL longo demais: {0} bytes")]
    LengthOverflow(usize),
    #[error("schema TL inválido na linha {line}: {reason}")]
    InvalidSchema { line: usize, reason: String },
    #[error("construtor desconhecido: {0}")]
    UnknownConstructor(String),
    #[error("construtor 0x{0:08x} não está no schema")]
    UnknownConstructorId(u32),
    #[error("campo obrigatório ausente: {0}")]
    MissingField(String),
    #[error("tipo incompatível para {field}: esperado {expected}, recebido {actual}")]
    TypeMismatch {
        field: String,
        expected: String,
        actual: String,
    },
    #[error("valor inválido: {0}")]
    InvalidValue(String),
    #[error("gzip inválido: {0}")]
    Gzip(String),
    #[error("dados excedem o teto de descompressão ({0} bytes)")]
    DecompressionLimit(usize),
}

pub type Result<T> = std::result::Result<T, TlError>;
