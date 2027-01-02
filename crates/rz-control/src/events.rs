//! Conversão de `rz_hub::AccountEvent` para JSON estável.
//!
//! Todo evento carrega `account` e `platform` — consumidores do stream
//! (CLI, testes E2E, integrações) nunca adivinham a origem.
//! Conteúdo de mensagens trafega apenas pelo socket local (0600); nunca é
//! logado.

use rz_hub::AccountEvent;
use serde_json::{json, Value};

/// Nome estável do evento (usado em filtros e no campo `event`).
pub fn event_name(ev: &AccountEvent) -> &'static str {
    match ev {
        AccountEvent::StateChanged { state, .. } => match state {
            rz_hub::AccountState::Connected => "connected",
            rz_hub::AccountState::Disconnected => "disconnected",
            rz_hub::AccountState::Connecting => "connecting",
            rz_hub::AccountState::LoggedOut => "logged_out",
            rz_hub::AccountState::Qr { .. } => "qr",
            _ => "state_changed",
        },
        AccountEvent::Qr { .. } => "qr",
        AccountEvent::Message { .. } => "message",
        AccountEvent::MessageEdited { .. } => "message_edited",
        AccountEvent::MessagesDeleted { .. } => "messages_deleted",
        AccountEvent::Reaction { .. } => "reaction",
        AccountEvent::Receipt { .. } => "receipt",
        AccountEvent::Presence { .. } => "presence",
        AccountEvent::PairError { .. } => "pair_error",
        AccountEvent::ChatInvalidated { .. } => "chat_invalidated",
        AccountEvent::MediaReady { .. } => "media_ready",
        AccountEvent::AvatarReady { .. } => "avatar_ready",
        AccountEvent::TgAuthState { .. } => "tg_auth_state",
        AccountEvent::LoggedOut { .. } => "logged_out",
    }
}

/// Chat associado ao evento, quando houver (para filtro por conversa).
pub fn event_chat(ev: &AccountEvent) -> Option<&str> {
    match ev {
        AccountEvent::Message { message, .. } => Some(&message.chat),
        AccountEvent::MessageEdited { chat, .. }
        | AccountEvent::MessagesDeleted { chat, .. }
        | AccountEvent::Reaction { chat, .. }
        | AccountEvent::Receipt { chat, .. }
        | AccountEvent::Presence { chat, .. }
        | AccountEvent::MediaReady { chat, .. }
        | AccountEvent::AvatarReady { chat, .. } => Some(chat),
        _ => None,
    }
}

/// Conta associada ao evento (para filtro por conta).
pub fn event_account(ev: &AccountEvent) -> &str {
    match ev {
        AccountEvent::StateChanged { account, .. }
        | AccountEvent::Qr { account, .. }
        | AccountEvent::Message { account, .. }
        | AccountEvent::MessageEdited { account, .. }
        | AccountEvent::MessagesDeleted { account, .. }
        | AccountEvent::Reaction { account, .. }
        | AccountEvent::Receipt { account, .. }
        | AccountEvent::Presence { account, .. }
        | AccountEvent::PairError { account, .. }
        | AccountEvent::ChatInvalidated { account, .. }
        | AccountEvent::MediaReady { account, .. }
        | AccountEvent::AvatarReady { account, .. }
        | AccountEvent::TgAuthState { account, .. }
        | AccountEvent::LoggedOut { account, .. } => account,
    }
}

pub fn event_to_json(ev: &AccountEvent) -> Value {
    // os envelopes já são serde-serializáveis com tag type — renomeamos a
    // chave para `event` mantendo compatibilidade com consumidores antigos
    let mut v = serde_json::to_value(ev).unwrap_or_else(|_| json!({}));
    if let Some(obj) = v.as_object_mut() {
        if let Some(t) = obj.remove("type") {
            obj.insert("event".into(), t);
        }
    }
    v
}
