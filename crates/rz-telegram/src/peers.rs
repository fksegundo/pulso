//! Resolução e cache de peers: users/chats/channels dos envelopes de updates
//! e respostas RPC viram linhas em `tg_peers` com `access_hash`.

use rz_store::{tg_peer_key, TgPeer};
use rz_tl::{Object, Value};

use crate::updates::ingest_message_pub;
use crate::TgClient;

/// Ingere vetor de `User` de um envelope.
pub(crate) fn ingest_users(client: &TgClient, users: &[Value]) {
    for v in users {
        if let Value::Object(u) = v {
            ingest_user(client, u);
        }
    }
}

/// Ingere vetor de `Chat` de um envelope.
pub(crate) fn ingest_chats(client: &TgClient, chats: &[Value]) {
    for v in chats {
        if let Value::Object(c) = v {
            ingest_chat(client, c);
        }
    }
}

fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

/// Um `user`/`userEmpty` individual.
pub(crate) fn ingest_user(client: &TgClient, u: &Object) {
    let Some(id) = u.get_i64("id") else { return };
    let peer = TgPeer {
        peer_key: tg_peer_key("user", id),
        peer_id: id,
        kind: "user".into(),
        access_hash: if u.bool_field("min") {
            None
        } else {
            u.get_i64("access_hash")
        },
        username: u.get_str("username").map(str::to_string),
        phone: u.get_str("phone").map(str::to_string),
        title: None,
        first_name: u.get_str("first_name").map(str::to_string),
        last_name: u.get_str("last_name").map(str::to_string),
        is_bot: u.bool_field("bot"),
        updated: now(),
    };
    if let Err(e) = client.store().upsert_tg_peer(&peer) {
        tracing::warn!(%e, "falha ao gravar peer user");
    }
    if let Some(name) = peer.display_name() {
        let _ = client.store().upsert_chat(&peer.peer_key, Some(&name), 0);
    }
}

/// Um `chat`/`channel`/`chatEmpty` individual.
pub(crate) fn ingest_chat(client: &TgClient, c: &Object) {
    let Some(id) = c.get_i64("id") else { return };
    let (kind, is_channel) = match c.name.as_str() {
        "channel" | "channelForbidden" => ("channel", true),
        "chatForbidden" | "chat" | "chatEmpty" => ("chat", false),
        _ => return,
    };
    let peer = TgPeer {
        peer_key: tg_peer_key(kind, id),
        peer_id: id,
        kind: kind.into(),
        access_hash: if c.bool_field("min") {
            None
        } else {
            c.get_i64("access_hash")
        },
        username: c.get_str("username").map(str::to_string),
        phone: None,
        title: c.get_str("title").map(str::to_string),
        first_name: None,
        last_name: None,
        is_bot: false,
        updated: now(),
    };
    if is_channel {
        let key = format!("tg:is_group:{}", peer.peer_key);
        if c.bool_field("megagroup") {
            let _ = client.store().kv_set(&key, b"1");
        } else if c.bool_field("broadcast") {
            let _ = client.store().kv_set(&key, b"0");
        }
    }
    if let Err(e) = client.store().upsert_tg_peer(&peer) {
        tracing::warn!(%e, "falha ao gravar peer chat/channel");
    }
    if let Some(title) = &peer.title {
        let _ = client.store().upsert_chat(&peer.peer_key, Some(title), 0);
    }
}

/// Ingere vetor de `Message` do getHistory — cada uma vira linha local.
pub(crate) fn ingest_message_objects(client: &TgClient, messages: &[Value], chat_hint: &str) {
    for v in messages {
        if let Value::Object(m) = v {
            ingest_message_pub(client, m, chat_hint);
        }
    }
}
