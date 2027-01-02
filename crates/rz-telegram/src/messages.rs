//! Envio e manipulação de mensagens: texto, reply, edição, revogação,
//! reações, leitura, digitando e histórico sob demanda.

use rz_tl::{api, Object, Value};

use crate::error::{Result, TgError};
use crate::peers::ingest_message_objects;
use crate::TgClient;

/// Gera `random_id` de 64 bits para envio (deduplicação do lado do servidor).
fn random_id() -> i64 {
    let mut b = [0u8; 8];
    if getrandom::fill(&mut b).is_err() {
        return 1;
    }
    i64::from_le_bytes(b)
}

impl TgClient {
    /// Resolve um `peer_key` (`tg:user:N` etc) para o inputPeer da RPC usando
    /// o `access_hash` cacheado — sem ele o Telegram recusa a operação.
    pub(crate) fn input_peer(&self, peer_key: &str) -> Result<Object> {
        let parts: Vec<&str> = peer_key.split(':').collect();
        if parts.len() != 3 || parts[0] != "tg" {
            return Err(TgError::UnknownPeer(peer_key.into()));
        }
        let id: i64 = parts[2]
            .parse()
            .map_err(|_| TgError::UnknownPeer(peer_key.into()))?;
        let peer = self
            .store()
            .tg_peer(peer_key)?
            .ok_or_else(|| TgError::UnknownPeer(peer_key.into()))?;
        match parts[1] {
            "user" => {
                // conversa conosco mesmos (mensagens salvas)
                if let Ok(Some(sess)) = self.store().tg_session() {
                    if sess.user_id == Some(id) {
                        return Ok(api::input_peer_self());
                    }
                }
                let hash = peer
                    .access_hash
                    .ok_or_else(|| TgError::UnknownPeer(format!("{peer_key} sem access_hash")))?;
                Ok(api::input_peer_user(id, hash))
            }
            "chat" => Ok(api::input_peer_chat(id)),
            "channel" => {
                let hash = peer
                    .access_hash
                    .ok_or_else(|| TgError::UnknownPeer(format!("{peer_key} sem access_hash")))?;
                Ok(api::input_peer_channel(id, hash))
            }
            _ => Err(TgError::UnknownPeer(peer_key.into())),
        }
    }

    /// Resolve @username ou telefone para `peer_key`, consultando o Telegram
    /// quando o cache local não conhece.
    pub async fn resolve_peer(&self, username_or_phone: &str) -> Result<String> {
        if username_or_phone.starts_with("tg:") {
            return Ok(username_or_phone.to_string());
        }
        if let Some(peer) = self.store().tg_resolve_peer(username_or_phone)? {
            return Ok(peer.peer_key);
        }
        let query = if username_or_phone
            .trim_start_matches('@')
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_')
            && !username_or_phone
                .trim_start_matches('+')
                .chars()
                .all(|c| c.is_ascii_digit())
        {
            Object::new("contacts.resolveUsername")
                .field("username", username_or_phone.trim_start_matches('@'))
        } else {
            let digits: String = username_or_phone
                .chars()
                .filter(char::is_ascii_digit)
                .collect();
            Object::new("contacts.resolvePhone").field("phone", digits)
        };
        let result = self.invoke(&query).await?;
        if let Some(users) = result.get_vector("users") {
            crate::peers::ingest_users(self, users);
        }
        if let Some(chats) = result.get_vector("chats") {
            crate::peers::ingest_chats(self, chats);
        }
        let peer_obj = result
            .get_object("peer")
            .ok_or(TgError::UnknownPeer(username_or_phone.into()))?;
        let key = crate::updates::peer_key_of(peer_obj);
        if key.is_empty() {
            return Err(TgError::UnknownPeer(username_or_phone.into()));
        }
        Ok(key)
    }

    /// Envia texto simples. Devolve o id numérico da mensagem.
    pub async fn send_text(&self, chat: &str, text: &str) -> Result<i32> {
        self.send_text_reply(chat, text, None).await
    }

    /// Envia texto, opcionalmente como resposta a `reply_to`.
    pub async fn send_text_reply(
        &self,
        chat: &str,
        text: &str,
        reply_to: Option<i32>,
    ) -> Result<i32> {
        let peer = self.input_peer(chat)?;
        let random = random_id();
        let mut query = api::messages_send_message(peer, text, random);
        if let Some(id) = reply_to {
            query.set("reply_to", Value::Object(api::input_reply_to_message(id)));
            query.set("flags", Value::Int(1)); // bit 0: reply_to presente
        }
        let result = self.invoke(&query).await?;
        let msg_id = extract_sent_id(&result).unwrap_or(0);
        persist_outgoing(self, chat, msg_id, text, &result);
        Ok(msg_id)
    }

    /// Edita o texto de uma mensagem nossa.
    pub async fn edit_message(&self, chat: &str, msg_id: i32, text: &str) -> Result<()> {
        let peer = self.input_peer(chat)?;
        let query = api::messages_edit_message(peer, msg_id, text);
        self.invoke(&query).await?;
        let _ = self
            .store()
            .message_edit_body_in_chat(chat, &msg_id.to_string(), text);
        Ok(())
    }

    /// Apaga mensagens. `revoke` apaga para todos; senão só localmente.
    pub async fn delete_messages(&self, chat: &str, ids: &[i32], revoke: bool) -> Result<()> {
        let is_channel = chat.starts_with("tg:channel:");
        let query = if is_channel {
            let channel = self.input_channel_of(chat)?;
            Object::new("channels.deleteMessages")
                .field("channel", channel)
                .field("id", ids.iter().map(|i| Value::Int(*i)).collect::<Vec<_>>())
        } else {
            api::messages_delete_messages(ids.to_vec(), revoke)
        };
        self.invoke(&query).await?;
        for id in ids {
            let _ = self
                .store()
                .message_delete_local_in_chat(chat, &id.to_string());
        }
        Ok(())
    }

    /// Reage com emoji (ou remove reação com string vazia).
    pub async fn send_reaction(&self, chat: &str, msg_id: i32, emoji: &str) -> Result<()> {
        let peer = self.input_peer(chat)?;
        let query = api::messages_send_reaction(peer, msg_id, emoji);
        self.invoke(&query).await?;
        Ok(())
    }

    /// Marca como lida até `max_id` (0 = tudo).
    pub async fn read_history(&self, chat: &str, max_id: i32) -> Result<()> {
        if chat.starts_with("tg:channel:") {
            let channel = self.input_channel_of(chat)?;
            let query = api::channels_read_history(channel, max_id);
            self.invoke(&query).await?;
        } else {
            let peer = self.input_peer(chat)?;
            let query = api::messages_read_history(peer, max_id);
            self.invoke(&query).await?;
        }
        let _ = self.store().chat_set_unread(chat, 0);
        Ok(())
    }

    /// Indicador de digitando/gravando. `action`: typing, `record_audio`, `upload_*`
    pub async fn set_typing(&self, chat: &str, recording: bool) -> Result<()> {
        let peer = self.input_peer(chat)?;
        let action = if recording {
            api::send_message_record_audio()
        } else {
            api::send_message_typing()
        };
        let query = api::messages_set_typing(peer, action);
        self.invoke(&query).await?;
        Ok(())
    }

    /// `inputChannel` a partir de `peer_key` de canal.
    pub(crate) fn input_channel_of(&self, peer_key: &str) -> Result<Object> {
        let id: i64 = peer_key
            .strip_prefix("tg:channel:")
            .and_then(|s| s.parse().ok())
            .ok_or_else(|| TgError::UnknownPeer(peer_key.into()))?;
        let peer = self
            .store()
            .tg_peer(peer_key)?
            .ok_or_else(|| TgError::UnknownPeer(peer_key.into()))?;
        let hash = peer
            .access_hash
            .ok_or_else(|| TgError::UnknownPeer(format!("{peer_key} sem access_hash")))?;
        Ok(api::input_channel(id, hash))
    }

    /// Histórico sob demanda — backfill da nuvem para o banco local.
    /// Devolve quantas mensagens novas foram persistidas.
    pub async fn backfill(&self, chat: &str, limit: i32, offset_id: i32) -> Result<u32> {
        let peer = self.input_peer(chat)?;
        let query = api::messages_get_history(peer, offset_id, limit);
        let result = self.invoke(&query).await?;
        if let Some(users) = result.get_vector("users") {
            crate::peers::ingest_users(self, users);
        }
        if let Some(chats) = result.get_vector("chats") {
            crate::peers::ingest_chats(self, chats);
        }
        let inserted = result.get_vector("messages").map_or(0, |msgs| {
            ingest_message_objects(self, msgs, chat);
            msgs.len() as u32
        });
        Ok(inserted)
    }

    /// Fixa ou desafixa a conversa no Telegram e atualiza o banco local.
    pub async fn set_chat_pinned(&self, chat: &str, pinned: bool) -> Result<()> {
        let _ = self.store().chat_set_pinned(chat, pinned);
        let peer = self.input_peer(chat)?;
        let query = api::messages_toggle_dialog_pin(peer, pinned);
        self.invoke(&query).await?;
        Ok(())
    }

    /// Silencia (ou reativa, se `mute_until <= 0`) notificações da conversa no Telegram.
    pub async fn set_chat_mute(&self, chat: &str, mute_until: i64) -> Result<()> {
        let _ = self.store().chat_set_mute(chat, mute_until);
        let peer = self.input_peer(chat)?;
        let tl_until = if mute_until <= 0 {
            0
        } else {
            mute_until.min(i64::from(i32::MAX)) as i32
        };
        let query = api::account_update_notify_settings(peer, tl_until);
        self.invoke(&query).await?;
        Ok(())
    }

    /// Solicita transcrição nativa de áudio via `messages.transcribeAudio`.
    /// Retorna `Ok(Some(text))` se o servidor já devolveu o texto, ou `Ok(None)`
    /// se ainda está pendente (chegará por `updateTranscribedAudio`).
    pub async fn transcribe_audio(&self, chat: &str, msg_id: i32) -> Result<Option<String>> {
        let peer = self.input_peer(chat)?;
        let query = api::messages_transcribe_audio(peer, msg_id);
        let result = self.invoke(&query).await?;
        let text = result
            .get_str("text")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        if let Some(ref t) = text {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_secs() as i64);
            let _ = self
                .store()
                .save_transcription(chat, &msg_id.to_string(), t, now);
        }
        Ok(text)
    }
}

/// Id da mensagem enviada a partir de `updates`/`updateShortSentMessage`.
pub(crate) fn extract_sent_id_pub(result: &Object) -> Option<i32> {
    extract_sent_id(result)
}

fn extract_sent_id(result: &Object) -> Option<i32> {
    if result.name == "updateShortSentMessage" {
        return result.get_i32("id");
    }
    // updates: procura updateMessageID ou updateNewMessage com a mensagem
    result.get_vector("updates").and_then(|updates| {
        for u in updates {
            if let Value::Object(obj) = u {
                if obj.name == "updateMessageID" {
                    if let Some(id) = obj.get_i32("id") {
                        return Some(id);
                    }
                }
                if obj.name == "updateNewMessage" || obj.name == "updateNewChannelMessage" {
                    if let Some(Value::Object(msg)) = obj.get("message") {
                        if let Some(id) = msg.get_i32("id") {
                            return Some(id);
                        }
                    }
                }
            }
        }
        None
    })
}

/// Persistência otimista: a cópia DSM do Telegram nem sempre volta rápido,
/// e a UI precisa da bolha na hora (mesma lição do `WhatsApp`).
fn persist_outgoing(client: &TgClient, chat: &str, msg_id: i32, text: &str, result: &Object) {
    let ts = result
        .get_i64("date")
        .or_else(|| {
            result.get_vector("updates").and_then(|u| {
                u.iter().find_map(|v| {
                    v.as_object()
                        .and_then(|o| o.get_object("message"))
                        .and_then(|m| m.get_i64("date"))
                })
            })
        })
        .unwrap_or_else(|| {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_secs() as i64)
        });
    let me = client
        .store()
        .tg_session()
        .ok()
        .flatten()
        .and_then(|s| s.user_id)
        .map(|id| rz_store::tg_peer_key("user", id))
        .unwrap_or_default();
    let stored = rz_store::StoredMessage {
        chat_jid: chat.to_string(),
        msg_id: msg_id.to_string(),
        sender: me,
        ts,
        from_me: true,
        kind: "text".into(),
        body: Some(text.to_string()),
        raw: None,
        media_path: None,
        status: "sent".into(),
        quoted_id: None,
        quoted_body: None,
        reactions: None,
    };
    let _ = client.store().insert_message(&stored);
    let _ = client.store().upsert_chat(chat, None, ts);
}
