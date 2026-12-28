//! Erros do cliente.

use thiserror::Error;

#[derive(Debug, Error)]
pub enum ClientError {
    #[error("websocket: {0}")]
    WebSocket(#[from] tokio_tungstenite::tungstenite::Error),
    #[error("handshake de noise: {0}")]
    Noise(#[from] rz_noise::NoiseError),
    #[error("protocolo binário: {0}")]
    Binary(#[from] rz_binary::BinaryError),
    #[error("signal: {0}")]
    Signal(#[from] rz_signal::SignalError),
    #[error("armazenamento: {0}")]
    Store(#[from] rz_store::StoreError),
    #[error("protobuf inválido")]
    ProtoDecode,
    #[error("socket fechado")]
    SocketClosed,
    #[error("tempo esgotado esperando resposta")]
    Timeout,
    #[error("resposta de IQ com erro: code={code} text={text}")]
    IqError { code: String, text: String },
    #[error("pareamento falhou: {0}")]
    Pairing(String),
    #[error("sessão encerrada pelo servidor (logout)")]
    LoggedOut,
    #[error("stream:error do servidor: {0}")]
    StreamError(String),
    #[error("não conectado")]
    NotConnected,
    #[error("não pareado")]
    NotPaired,
    #[error("certificado do servidor inválido: {0}")]
    CertVerification(String),
    #[error("sem sessão de criptografia com {0}")]
    NoSession(String),
    #[error("identidade do contato mudou")]
    IdentityChanged,
    #[error("erro interno: {0}")]
    Internal(String),
}

pub type Result<T> = std::result::Result<T, ClientError>;
