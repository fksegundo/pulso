//! Erros da camada de hub.

use thiserror::Error;

#[derive(Debug, Error)]
pub enum HubError {
    #[error("store: {0}")]
    Store(#[from] rz_store::StoreError),
    #[error("whatsapp: {0}")]
    WhatsApp(#[from] rz_client::ClientError),
    #[error("telegram: {0}")]
    Telegram(#[from] rz_telegram::TgError),
    #[error("conta não encontrada: {0}")]
    AccountNotFound(String),
    #[error("conta já existe: {0}")]
    AccountExists(String),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("json: {0}")]
    Json(#[from] serde_json::Error),
    #[error("entrada inválida: {0}")]
    InvalidInput(String),
    #[error("operação não suportada nesta plataforma: {0}")]
    Unsupported(&'static str),
    #[error("conta desconectada")]
    Disconnected,
    #[error("{0}")]
    Internal(String),
}

pub type Result<T> = std::result::Result<T, HubError>;
