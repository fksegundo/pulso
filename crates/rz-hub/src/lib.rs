//! Camada unificada multi-conta e multi-plataforma.
//!
//! `AccountHub` gerencia várias contas simultâneas de `WhatsApp` e Telegram —
//! cada uma com seu próprio SQLite (flock exclusivo) e diretório de mídia —
//! e expõe uma interface única consumida pelo Desktop (`rz-app`), pelo CLI
//! (`pulso-cli` via `rz-control`) e pelo servidor HTTP (`pulso-api`).
//!
//! Nada de shims de retrocompatibilidade: as três aplicações falam a mesma
//! língua (`AccountBackend`) e o encaminhamento cross-plataforma vive aqui,
//! uma vez só.

#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]
mod backend;
mod error;
mod event;
mod forward;
mod hub;
mod registry;

pub use backend::{AccountBackend, BackendKind, MediaKind};
pub use error::{HubError, Result};
pub use event::{AccountEvent, UnifiedChat, UnifiedMessage};
pub use forward::{forward_between, forward_between_in_chat, ForwardOutcome};
pub use hub::{translate_tg_event, translate_wa_event, AccountHub};
pub use registry::{suggest_color, AccountEntry, AccountRegistry};

/// Plataforma de uma conta/instância.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Platform {
    WhatsApp,
    Telegram,
}

impl Platform {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::WhatsApp => "whatsapp",
            Self::Telegram => "telegram",
        }
    }

    /// Tag curta exibida nos badges das UIs (`WA`/`TG`).
    #[must_use]
    pub fn badge(self) -> &'static str {
        match self {
            Self::WhatsApp => "WA",
            Self::Telegram => "TG",
        }
    }
}

impl std::fmt::Display for Platform {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for Platform {
    type Err = HubError;
    fn from_str(s: &str) -> Result<Self> {
        match s.to_ascii_lowercase().as_str() {
            "whatsapp" | "wa" => Ok(Self::WhatsApp),
            "telegram" | "tg" => Ok(Self::Telegram),
            other => Err(HubError::InvalidInput(format!(
                "plataforma desconhecida: {other}"
            ))),
        }
    }
}

/// Estado unificado de uma conta, agregando os estados das duas plataformas.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum AccountState {
    Disconnected,
    Connecting,
    /// QR disponível para escaneamento (pareamento `WhatsApp` ou login Telegram).
    Qr {
        payload: String,
    },
    TgAwaitingPhone,
    TgAwaitingCode {
        phone: String,
        code_type: String,
    },
    TgAwaitingPassword {
        hint: String,
    },
    TgAwaitingQrScan,
    Connected,
    LoggedOut,
}

impl AccountState {
    /// Nome estável do estado para serialização plana e comparações.
    #[must_use]
    pub fn name(&self) -> &'static str {
        match self {
            Self::Disconnected => "disconnected",
            Self::Connecting => "connecting",
            Self::Qr { .. } => "qr",
            Self::TgAwaitingPhone => "tg_awaiting_phone",
            Self::TgAwaitingCode { .. } => "tg_awaiting_code",
            Self::TgAwaitingPassword { .. } => "tg_awaiting_password",
            Self::TgAwaitingQrScan => "tg_awaiting_qr",
            Self::Connected => "connected",
            Self::LoggedOut => "logged_out",
        }
    }
}
