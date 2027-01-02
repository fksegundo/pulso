//! Processamento de updates: conversão de objetos TL em eventos internos,
//! persistência de mensagens e manutenção dos cursores pts/qts/seq.
//!
//! Invariante crítica (mesma do Signal no WhatsApp): os cursores são
//! persistidos **antes** de confirmar o processamento, senão um crash no
//! meio do lote perde updates para sempre — o Telegram não reenvia o que
//! já foi confirmado pelo seq.

use rz_store::{tg_peer_key, StoredMessage};
use rz_tl::{Object, Value};

use crate::{TgClient, TgEvent, TgMessageEvent};

/// Ponto de entrada: despacha pelo tipo do envelope de updates.
pub(crate) fn process(client: &TgClient, obj: &Object) {
    match obj.name.as_str() {
        "updates" | "updatesCombined" => {
            // lacuna de seq antes de processar — recupera sem sobrescrever o cursor atual
            let seq_start = obj.get_i64("seq_start").unwrap_or(0);
            let seq_end = obj.get_i64("seq").unwrap_or(0);
            if client.check_seq_gap(seq_start, seq_end) {
                tracing::info!(seq_start, seq_end, "lacuna de seq — recuperando difference");
                spawn_difference_recovery(client);
                return;
            }
            if let Some(users) = obj.get_vector("users") {
                crate::peers::ingest_users(client, users);
            }
            if let Some(chats) = obj.get_vector("chats") {
                crate::peers::ingest_chats(client, chats);
            }
            if let Some(updates) = obj.get_vector("updates") {
                for update in updates {
                    if let Value::Object(u) = update {
                        process_update(client, u);
                    }
                }
            }
            persist_cursors_from_envelope(client, obj);
        }
        "updateShort" => {
            if let Some(Value::Object(u)) = obj.get("update") {
                process_update(client, u);
            }
        }
        "updateShortMessage" | "updateShortChatMessage" => {
            process_short_message(client, obj);
            persist_pts(client, obj);
        }
        "updateShortSentMessage" => {
            // confirmação de envio nosso — a persistência otimista já cobriu
            persist_pts(client, obj);
        }
        "updatesTooLong" => {
            tracing::info!("updatesTooLong — disparando difference recovery");
            spawn_difference_recovery(client);
        }
        _ => {
            tracing::debug!(name = %obj.name, "envelope de updates desconhecido");
        }
    }
}

fn persist_cursors_from_envelope(client: &TgClient, obj: &Object) {
    let store = client.store();
    let Ok(Some(mut sess)) = store.tg_session() else {
        return;
    };
    if let Some(seq) = obj.get_i64("seq") {
        sess.seq = seq;
    }
    if let Some(date) = obj.get_i64("date") {
        sess.date = date;
    }
    if obj.get_i64("seq").is_some() || obj.get_i64("date").is_some() {
        if let Err(e) = store.save_tg_session(&sess) {
            tracing::warn!(%e, "falha ao persistir cursores de updates");
        }
    }
}

/// Um update individual dentro do envelope.
pub(crate) fn process_update_pub(client: &TgClient, update: &Object) {
    process_update(client, update);
}

fn spawn_difference_recovery(client: &TgClient) {
    let this = client.clone();
    tokio::spawn(async move {
        if let Err(e) = this.recover_difference().await {
            tracing::warn!(%e, "recuperação de difference falhou");
        }
    });
}

fn process_update(client: &TgClient, update: &Object) {
    match update.name.as_str() {
        "updateNewMessage" | "updateEditMessage" => {
            if let Some(Value::Object(msg)) = update.get("message") {
                ingest_message(client, msg, update.name.contains("Edit"));
            }
            persist_pts(client, update);
        }
        "updateNewChannelMessage" | "updateEditChannelMessage" => {
            let mut channel_id = None;
            if let Some(Value::Object(msg)) = update.get("message") {
                channel_id = msg
                    .get_object("peer_id")
                    .and_then(|p| p.get_i64("channel_id"));
                ingest_message(client, msg, update.name.contains("Edit"));
            }
            if let Some(cid) = channel_id {
                persist_channel_pts(client, cid, update);
            }
        }
        "updateDeleteMessages" => {
            let ids: Vec<i32> = update
                .get_vector("messages")
                .map(|v| v.iter().filter_map(Value::as_i32).collect())
                .unwrap_or_default();
            for id in &ids {
                let _ = client.store().message_delete_local(&id.to_string());
            }
            client.emit(TgEvent::MessagesDeleted {
                chat: String::new(),
                ids,
            });
            persist_pts(client, update);
        }
        "updateDeleteChannelMessages" => {
            let channel_id = update.get_i64("channel_id").unwrap_or(0);
            let chat = tg_peer_key("channel", channel_id);
            let ids: Vec<i32> = update
                .get_vector("messages")
                .map(|v| v.iter().filter_map(Value::as_i32).collect())
                .unwrap_or_default();
            for id in &ids {
                let _ = client
                    .store()
                    .message_delete_local_in_chat(&chat, &id.to_string());
            }
            client.emit(TgEvent::MessagesDeleted { chat, ids });
            if channel_id != 0 {
                persist_channel_pts(client, channel_id, update);
            }
        }
        "updateUserTyping" | "updateChatUserTyping" | "updateChannelUserTyping" => {}
        "updateReadHistoryInbox" | "updateReadHistoryOutbox" => {
            persist_pts(client, update);
        }
        "updateReadChannelInbox" | "updateReadChannelOutbox" => {
            if let Some(cid) = update.get_i64("channel_id") {
                persist_channel_pts(client, cid, update);
            }
        }
        "updateLoginToken" => {
            // QR confirmado no telefone — acorda o watcher imediatamente
            client.shared().qr_notify.notify_waiters();
            client.emit(TgEvent::ChatInvalidated);
        }
        "updateDialogPinned" => {
            if let Some(dp) = update.get_object("peer") {
                if let Some(peer) = dp.get_object("peer") {
                    let key = peer_key_of(peer);
                    if !key.is_empty() {
                        let _ = client
                            .store()
                            .chat_set_pinned(&key, update.bool_field("pinned"));
                        client.emit(TgEvent::ChatInvalidated);
                    }
                }
            }
        }
        "updateNotifySettings" => {
            if let Some(np) = update.get_object("peer") {
                if let Some(peer) = np.get_object("peer") {
                    let key = peer_key_of(peer);
                    if !key.is_empty() {
                        let mute_until = update
                            .get_object("notify_settings")
                            .and_then(|ns| ns.get_i64("mute_until"))
                            .unwrap_or(0);
                        let _ = client.store().chat_set_mute(&key, mute_until);
                        client.emit(TgEvent::ChatInvalidated);
                    }
                }
            }
        }
        "updateTranscribedAudio" => {
            if let (Some(peer), Some(msg_id), Some(text)) = (
                update.get_object("peer"),
                update.get_i32("msg_id"),
                update.get_str("text"),
            ) {
                let chat = peer_key_of(peer);
                if !chat.is_empty() && !text.trim().is_empty() {
                    let now = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map_or(0, |d| d.as_secs() as i64);
                    let _ = client.store().save_transcription(
                        &chat,
                        &msg_id.to_string(),
                        text.trim(),
                        now,
                    );
                    client.emit(TgEvent::ChatInvalidated);
                }
            }
        }
        _ => {
            tracing::trace!(name = %update.name, "update ignorado");
        }
    }
}

fn persist_pts(client: &TgClient, update: &Object) {
    let Some(pts) = update.get_i64("pts") else {
        return;
    };
    let pts_count = update.get_i64("pts_count").unwrap_or(1);
    let store = client.store();
    if let Ok(Some(mut sess)) = store.tg_session() {
        if sess.pts > 0 && sess.pts + pts_count < pts {
            // lacuna de pts: não avançar o cursor, recuperar via getDifference
            tracing::info!(local = sess.pts, pts, pts_count, "lacuna de pts detectada");
            spawn_difference_recovery(client);
            return;
        }
        if sess.pts == 0 || sess.pts + pts_count == pts {
            sess.pts = pts;
            let _ = store.save_tg_session(&sess);
        }
    }
}

fn persist_channel_pts(client: &TgClient, channel_id: i64, update: &Object) {
    let Some(pts) = update.get_i64("pts") else {
        return;
    };
    let key = format!("tg:pts:{channel_id}");
    let current = client
        .store()
        .kv_get(&key)
        .ok()
        .flatten()
        .and_then(|b| {
            std::str::from_utf8(&b)
                .ok()
                .and_then(|s| s.parse::<i64>().ok())
        })
        .unwrap_or(0);
    if pts > current {
        let _ = client.store().kv_set(&key, pts.to_string().as_bytes());
    }
}

/// updateShortMessage/ChatMessage: forma compacta de DM/grupo legado.
fn process_short_message(client: &TgClient, obj: &Object) {
    let is_chat = obj.name == "updateShortChatMessage";
    let (peer_key, sender) = if is_chat {
        let chat_id = obj.get_i64("chat_id").unwrap_or(0);
        let from = obj.get_i64("from_id").unwrap_or(0);
        (tg_peer_key("chat", chat_id), tg_peer_key("user", from))
    } else {
        let user_id = obj.get_i64("user_id").unwrap_or(0);
        (tg_peer_key("user", user_id), tg_peer_key("user", user_id))
    };
    let event = TgMessageEvent {
        chat: peer_key,
        msg_id: obj.get_i32("id").unwrap_or(0),
        sender,
        ts: obj.get_i64("date").unwrap_or(0),
        from_me: obj.bool_field("out"),
        text: obj.get_str("message").map(str::to_string),
        kind: "text".into(),
        has_media: false,
    };
    persist_message_event(client, &event, "text");
    client.emit(TgEvent::Message(event));
}

/// Mensagem completa (construtor message) dentro de updateNewMessage.
fn ingest_message(client: &TgClient, msg: &Object, edited: bool) {
    ingest_message_impl(client, msg, edited, "");
}

/// Variante para backfill: `chat_hint` cobre mensagens sem peer legível.
pub(crate) fn ingest_message_pub(client: &TgClient, msg: &Object, chat_hint: &str) {
    ingest_message_impl(client, msg, false, chat_hint);
}

fn ingest_message_impl(client: &TgClient, msg: &Object, edited: bool, chat_hint: &str) {
    if msg.name != "message" {
        // messageEmpty/messageService: serviço vira linha de sistema depois
        return;
    }
    let peer = msg.get_object("peer_id");
    let mut chat = peer.map(peer_key_of).unwrap_or_default();
    if chat.is_empty() {
        chat = chat_hint.to_string();
    }
    if chat.is_empty() {
        return;
    }
    let from = msg.get_object("from_id").map(peer_key_of);
    let media_obj = msg.get("media").and_then(Value::as_object);
    let media_kind = classify_tg_media(media_obj);
    let event = TgMessageEvent {
        chat,
        msg_id: msg.get_i32("id").unwrap_or(0),
        sender: from.unwrap_or_default(),
        ts: msg.get_i64("date").unwrap_or(0),
        from_me: msg.bool_field("out"),
        text: msg.get_str("message").map(str::to_string),
        kind: media_kind.to_string(),
        has_media: media_kind != "text",
    };
    if let Some(media) = media_obj {
        crate::media::capture_media_meta(client, &event.chat, event.msg_id, media);
    }
    capture_tg_mentions(client, &event.chat, event.msg_id, msg);
    if edited {
        let body = event.text.clone().unwrap_or_default();
        if let Some(text) = &event.text {
            let _ = client.store().message_edit_body_in_chat(
                &event.chat,
                &event.msg_id.to_string(),
                text,
            );
        }
        client.emit(TgEvent::MessageEdited {
            chat: event.chat,
            msg_id: event.msg_id,
            body,
        });
    } else {
        persist_message_event(client, &event, media_kind);
        client.emit(TgEvent::Message(event));
    }
}

/// peer key canônico de um objeto peerUser/peerChat/peerChannel.
#[must_use]
pub fn peer_key_of(peer: &Object) -> String {
    match peer.name.as_str() {
        "peerUser" => peer.get_i64("user_id").map(|id| tg_peer_key("user", id)),
        "peerChat" => peer.get_i64("chat_id").map(|id| tg_peer_key("chat", id)),
        "peerChannel" => peer
            .get_i64("channel_id")
            .map(|id| tg_peer_key("channel", id)),
        _ => None,
    }
    .unwrap_or_default()
}

fn classify_tg_media(media: Option<&Object>) -> &'static str {
    let Some(m) = media else {
        return "text";
    };
    match m.name.as_str() {
        "messageMediaEmpty" | "messageMediaWebPage" => "text",
        "messageMediaPhoto" => "image",
        "messageMediaDocument" => {
            let doc = m.get_object("document");
            let is_sticker_attr =
                doc.and_then(|d| d.get_vector("attributes"))
                    .is_some_and(|attrs| {
                        attrs.iter().any(|a| {
                            a.as_object()
                                .is_some_and(|o| o.name == "documentAttributeSticker")
                        })
                    });
            let mime = doc.and_then(|d| d.get_str("mime_type")).unwrap_or("");
            if is_sticker_attr || mime == "image/webp" || mime == "application/x-tgsticker" {
                "sticker"
            } else if mime.starts_with("image/") {
                "image"
            } else if mime.starts_with("video/") {
                "video"
            } else if mime.starts_with("audio/") {
                "audio"
            } else {
                "document"
            }
        }
        _ => "media",
    }
}

/// Persiste menções `messageEntityMentionName` (menções por `user_id` sem `@username`)
/// em `kv` para a UI resolver e exibir links clicáveis para o perfil.
fn capture_tg_mentions(client: &TgClient, chat: &str, msg_id: i32, msg: &Object) {
    let Some(entities) = msg.get_vector("entities") else {
        return;
    };
    let mut pairs: Vec<(i32, i32, String)> = Vec::new();
    for e in entities {
        let Some(obj) = e.as_object() else {
            continue;
        };
        if obj.name == "messageEntityMentionName" {
            if let (Some(offset), Some(length), Some(uid)) = (
                obj.get_i32("offset"),
                obj.get_i32("length"),
                obj.get_i64("user_id"),
            ) {
                pairs.push((offset, length, tg_peer_key("user", uid)));
            }
        }
    }
    if !pairs.is_empty() {
        if let Ok(bytes) = serde_json::to_vec(&pairs) {
            let key = format!("tg:mentions:{chat}:{msg_id}");
            let _ = client.store().kv_set(&key, &bytes);
        }
    }
}

fn persist_message_event(client: &TgClient, event: &TgMessageEvent, kind: &str) {
    let stored = StoredMessage {
        chat_jid: event.chat.clone(),
        msg_id: event.msg_id.to_string(),
        sender: event.sender.clone(),
        ts: event.ts,
        from_me: event.from_me,
        kind: kind.to_string(),
        body: event.text.clone(),
        raw: None,
        media_path: None,
        status: String::new(),
        quoted_id: None,
        quoted_body: None,
        reactions: None,
    };
    match client.store().insert_message(&stored) {
        Ok(true) => {
            let _ = client.store().upsert_chat(&event.chat, None, event.ts);
            if !event.from_me {
                let _ = client.store().chat_inc_unread(&event.chat);
            }
        }
        Ok(false) => {}
        Err(e) => tracing::warn!(%e, "falha ao persistir mensagem telegram"),
    }
}
