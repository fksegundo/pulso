//! Conversão de `rz_client::Event` para JSON estável.
//!
//! Conteúdo de mensagens trafega apenas pelo socket local (0600); nunca é
//! logado.

use rz_client::Event;
use serde_json::{json, Value};

/// Nome estável do evento (usado em filtros e no campo `event`).
pub fn event_name(ev: &Event) -> &'static str {
    match ev {
        Event::MessageRevoked { .. } => "message_revoked",
        Event::AppStateSynced => "appstate_synced",
        Event::Reaction { .. } => "reaction",
        Event::MessageEdited { .. } => "message_edited",
        Event::QrCode(_) => "qr",
        Event::PairSuccess { .. } => "pair_success",
        Event::PairError(_) => "pair_error",
        Event::Connected => "connected",
        Event::Disconnected { .. } => "disconnected",
        Event::LoggedOut => "logged_out",
        Event::Message(_) => "message",
        Event::Undecryptable(_) => "undecryptable",
        Event::Receipt { .. } => "receipt",
        Event::Presence { .. } => "presence",
        Event::HistorySyncProgress { .. } => "history_sync",
        Event::StreamError(_) => "stream_error",
        Event::OfflineSyncPreview { .. } => "offline_sync_preview",
        Event::OfflineSyncCompleted { .. } => "offline_sync_completed",
        Event::RetryRequest { .. } => "retry_request",
        Event::MediaReady { .. } => "media_ready",
        Event::AvatarReady { .. } => "avatar_ready",
        Event::IdentityChanged { .. } => "identity_changed",
    }
}

/// Chat associado ao evento, quando houver (para filtro por conversa).
pub fn event_chat(ev: &Event) -> Option<&str> {
    match ev {
        Event::MessageRevoked { chat, .. }
        | Event::Reaction { chat, .. }
        | Event::MessageEdited { chat, .. }
        | Event::Receipt { chat, .. }
        | Event::Presence { chat, .. }
        | Event::RetryRequest { chat, .. }
        | Event::MediaReady { chat, .. }
        | Event::AvatarReady { chat, .. } => Some(chat),
        Event::Message(m) => Some(&m.chat),
        Event::Undecryptable(u) => Some(&u.chat),
        _ => None,
    }
}

pub fn event_to_json(ev: &Event) -> Value {
    let name = event_name(ev);
    match ev {
        Event::MessageRevoked { chat, msg_id } => {
            json!({"event": name, "chat": chat, "msg_id": msg_id})
        }
        Event::AppStateSynced | Event::Connected | Event::LoggedOut => json!({"event": name}),
        Event::Reaction {
            chat,
            target_msg_id,
            sender,
            emoji,
        } => {
            json!({"event": name, "chat": chat, "target_msg_id": target_msg_id, "sender": sender, "emoji": emoji})
        }
        Event::MessageEdited {
            chat,
            msg_id,
            new_body,
        } => {
            json!({"event": name, "chat": chat, "msg_id": msg_id, "new_body": new_body})
        }
        Event::QrCode(code) => json!({"event": name, "code": code}),
        Event::PairSuccess { jid } => json!({"event": name, "jid": jid}),
        Event::PairError(e) | Event::StreamError(e) => json!({"event": name, "error": e}),
        Event::Disconnected { reason } => json!({"event": name, "reason": reason}),
        Event::Message(m) => json!({
            "event": name,
            "chat": m.chat,
            "sender": m.sender,
            "id": m.id,
            "timestamp": m.timestamp,
            "from_me": m.from_me,
            "text": m.text,
            "type": m.content_type,
        }),
        Event::Undecryptable(u) => {
            json!({"event": name, "chat": u.chat, "sender": u.sender, "id": u.id, "reason": u.reason})
        }
        Event::Receipt {
            chat,
            id,
            receipt_type,
        } => {
            json!({"event": name, "chat": chat, "id": id, "receipt_type": receipt_type})
        }
        Event::Presence {
            chat,
            sender,
            state,
        } => {
            json!({"event": name, "chat": chat, "sender": sender, "state": state})
        }
        Event::HistorySyncProgress { chunk, total } => {
            json!({"event": name, "chunk": chunk, "total": total})
        }
        Event::OfflineSyncPreview {
            total,
            messages,
            receipts,
            notifications,
        } => json!({
            "event": name, "total": total, "messages": messages,
            "receipts": receipts, "notifications": notifications
        }),
        Event::OfflineSyncCompleted { count } => json!({"event": name, "count": count}),
        Event::RetryRequest {
            chat,
            sender,
            id,
            count,
        } => {
            json!({"event": name, "chat": chat, "sender": sender, "id": id, "count": count})
        }
        Event::MediaReady { chat, id, path } => {
            json!({"event": name, "chat": chat, "id": id, "path": path})
        }
        Event::AvatarReady { chat, path } => json!({"event": name, "chat": chat, "path": path}),
        Event::IdentityChanged { address } => json!({"event": name, "address": address}),
    }
}
