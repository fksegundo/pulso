//! Tipos unificados de eventos, conversas e mensagens.
//!
//! Todo evento carrega `account` (id) e `platform` — o consumidor nunca
//! precisa adivinhar de onde veio, e a visão "Todas" agrega sem ambiguidade
//! mesmo quando duas contas conversam com o mesmo contato.

use crate::Platform;

/// Mensagem normalizada cross-plataforma.
#[derive(Clone, Debug, serde::Serialize)]
pub struct UnifiedMessage {
    pub account: String,
    pub platform: Platform,
    pub chat: String,
    pub msg_id: String,
    pub sender: String,
    pub ts: i64,
    pub from_me: bool,
    /// `text`, `image`, `video`, `audio`, `voice`, `sticker`, `gif`,
    /// `document`, `media` ou `hidden`.
    pub kind: String,
    pub body: Option<String>,
    pub media_path: Option<String>,
    pub status: String,
    pub quoted_id: Option<String>,
    pub quoted_body: Option<String>,
    pub reactions: Option<String>,
}

impl UnifiedMessage {
    /// Converte uma linha do store (compartilhado pelas duas plataformas).
    #[must_use]
    pub fn from_stored(account: &str, platform: Platform, m: &rz_store::StoredMessage) -> Self {
        Self {
            account: account.to_string(),
            platform,
            chat: m.chat_jid.clone(),
            msg_id: m.msg_id.clone(),
            sender: m.sender.clone(),
            ts: m.ts,
            from_me: m.from_me,
            kind: m.kind.clone(),
            body: m.body.clone(),
            media_path: m.media_path.clone(),
            status: m.status.clone(),
            quoted_id: m.quoted_id.clone(),
            quoted_body: m.quoted_body.clone(),
            reactions: m.reactions.clone(),
        }
    }
}

/// Conversa normalizada para listagem.
#[derive(Clone, Debug, serde::Serialize)]
pub struct UnifiedChat {
    pub account: String,
    pub platform: Platform,
    pub id: String,
    pub name: Option<String>,
    pub last_ts: i64,
    pub unread: u32,
    pub pinned: bool,
    pub archived: bool,
    /// Rótulo da conta para badges (`WA · Trabalho`).
    pub account_label: String,
}

/// Evento envelopado do stream unificado.
#[derive(Clone, Debug, serde::Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AccountEvent {
    StateChanged {
        account: String,
        platform: Platform,
        state: crate::AccountState,
    },
    /// Novo QR de pareamento/login disponível.
    Qr {
        account: String,
        platform: Platform,
        payload: String,
    },
    Message {
        account: String,
        platform: Platform,
        message: Box<UnifiedMessage>,
    },
    MessageEdited {
        account: String,
        platform: Platform,
        chat: String,
        msg_id: String,
        body: String,
    },
    MessagesDeleted {
        account: String,
        platform: Platform,
        chat: String,
        ids: Vec<String>,
    },
    Reaction {
        account: String,
        platform: Platform,
        chat: String,
        msg_id: String,
        emoji: String,
    },
    /// Recibo de entrega/leitura recebido.
    Receipt {
        account: String,
        platform: Platform,
        chat: String,
        msg_id: String,
        receipt_type: String,
    },
    /// Indicador de presença (online/digitando/gravando).
    Presence {
        account: String,
        platform: Platform,
        chat: String,
        sender: String,
        state: String,
    },
    /// Erro durante pareamento.
    PairError {
        account: String,
        platform: Platform,
        reason: String,
    },
    ChatInvalidated {
        account: String,
        platform: Platform,
    },
    MediaReady {
        account: String,
        platform: Platform,
        chat: String,
        msg_id: String,
        path: String,
    },
    AvatarReady {
        account: String,
        platform: Platform,
        chat: String,
        path: String,
    },
    /// Login Telegram avançou de etapa (código enviado, 2FA pedida...).
    TgAuthState {
        account: String,
        state: crate::AccountState,
    },
    LoggedOut {
        account: String,
        platform: Platform,
    },
}
