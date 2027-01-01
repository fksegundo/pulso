//! Erros do cliente Telegram.

use thiserror::Error;

#[derive(Debug, Error)]
pub enum TgError {
    #[error("mtproto: {0}")]
    MtProto(#[from] rz_mtproto::MtError),
    #[error("tl: {0}")]
    Tl(#[from] rz_tl::TlError),
    #[error("store: {0}")]
    Store(#[from] rz_store::StoreError),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("rpc {code}: {message}")]
    Rpc {
        code: i32,
        message: String,
        /// DC de migração extraído de `*_MIGRATE_N`, quando presente.
        migrate_dc: Option<i32>,
    },
    #[error("conexão encerrada")]
    Disconnected,
    #[error("timeout aguardando resposta RPC")]
    RpcTimeout,
    #[error("estado inválido: {0}")]
    InvalidState(&'static str),
    #[error("autenticação necessária")]
    NotAuthorized,
    #[error("flood wait de {0}s — o Telegram pediu para aguardar")]
    FloodWait(u32),
    #[error("peer desconhecido ou sem access_hash: {0}")]
    UnknownPeer(String),
    #[error("{0}")]
    Internal(String),
}

impl TgError {
    /// Constrói erro a partir de um objeto `rpc_error` decodificado.
    #[must_use]
    pub fn from_rpc(code: i32, message: String) -> Self {
        // FLOOD_WAIT_N e *_MIGRATE_N carregam parâmetro no sufixo
        if let Some(rest) = message.strip_prefix("FLOOD_WAIT_") {
            if let Ok(secs) = rest.parse::<u32>() {
                return Self::FloodWait(secs);
            }
        }
        let migrate_dc = message.rsplit_once('_').and_then(|(head, tail)| {
            let dc = tail.parse::<i32>().ok()?;
            (head.ends_with("MIGRATE")
                || head == "PHONE_MIGRATE"
                || head == "FILE_MIGRATE"
                || head == "USER_MIGRATE"
                || head == "NETWORK_MIGRATE"
                || head == "STATS_MIGRATE")
                .then_some(dc)
        });
        Self::Rpc {
            code,
            message,
            migrate_dc,
        }
    }
}

pub type Result<T> = std::result::Result<T, TgError>;
