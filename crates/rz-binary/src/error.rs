use thiserror::Error;

#[derive(Debug, Error)]
pub enum BinaryError {
    #[error("fim de dados inesperado")]
    UnexpectedEof,
    #[error("token inválido {tag} na posição {pos}")]
    InvalidToken { tag: u8, pos: usize },
    #[error("nó inválido")]
    InvalidNode,
    #[error("JID inválido: {0}")]
    InvalidJid(String),
    #[error("valor compactado inválido: {0}")]
    InvalidPacked(String),
    #[error("tipo de conteúdo inválido")]
    InvalidContentType,
    #[error("chave de atributo não é string")]
    NonStringKey,
    #[error("erro zlib: {0}")]
    Zlib(#[source] std::io::Error),
    #[error("string muito longa para codificação compactada: {0} bytes")]
    PackedTooLong(usize),
    #[error("caractere inválido para codificação compactada: {0:?}")]
    PackedInvalidChar(char),
    #[error("profundidade máxima de aninhamento excedida")]
    MaxDepthExceeded,
    #[error("payload zlib excede limite máximo de descompressão")]
    DecompressedTooLarge,
}

pub type Result<T> = std::result::Result<T, BinaryError>;
