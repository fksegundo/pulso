//! Grupos, supergrupos e canais: criação, membros, títulos, convites e saída.
//!
//! No Telegram, "grupo legado" (`chat`) e "supergrupo/canal" (`channel`) são
//! objetos diferentes com RPCs diferentes — grupos novos grandes são sempre
//! canais megagroup; a API unificada aqui escolhe pelo tipo do peer.

use rz_tl::{api, Object, Value};

use crate::error::{Result, TgError};
use crate::TgClient;

/// Membro de grupo/canal normalizado para as UIs.
#[derive(Clone, Debug)]
pub struct TgMember {
    pub peer_key: String,
    pub display_name: Option<String>,
    pub username: Option<String>,
    /// `admin`, `creator` ou `member`.
    pub role: String,
}

impl TgClient {
    /// Cria grupo: até 200 membros vira `chat` legado; `megagroup=true`
    /// cria supergrupo (channel) — o recomendado hoje.
    pub async fn create_group(
        &self,
        title: &str,
        members: &[String],
        megagroup: bool,
    ) -> Result<String> {
        let users = self.input_users(members)?;
        if megagroup {
            let query = api::channels_create_channel(title, "", true);
            let result = self.invoke(&query).await?;
            if let Some(chats) = result.get_vector("chats") {
                crate::peers::ingest_chats(self, chats);
            }
            let key = channel_key_from_updates(&result)?;
            if !users.is_empty() {
                let channel = self.input_channel_of(&key)?;
                let invite = api::channels_invite_to_channel(channel, users);
                self.invoke(&invite).await?;
            }
            Ok(key)
        } else {
            let query = api::messages_create_chat(title, users);
            let result = self.invoke(&query).await?;
            if let Some(chats) = result.get_vector("chats") {
                crate::peers::ingest_chats(self, chats);
            }
            // chat legado: id vem em updateNewMessage/message/peer_id ou nos chats
            let key = result
                .get_vector("chats")
                .and_then(|chats| {
                    chats.iter().find_map(|c| {
                        c.as_object().and_then(|obj| {
                            (obj.name == "chat")
                                .then(|| obj.get_i64("id"))
                                .flatten()
                                .map(|id| rz_store::tg_peer_key("chat", id))
                        })
                    })
                })
                .ok_or_else(|| TgError::Internal("createChat sem chat no retorno".into()))?;
            Ok(key)
        }
    }

    /// Lista membros de um grupo/canal com papel e nome.
    pub async fn group_members(&self, chat: &str) -> Result<Vec<TgMember>> {
        if chat.starts_with("tg:chat:") {
            let chat_id: i64 = chat
                .strip_prefix("tg:chat:")
                .and_then(|s| s.parse().ok())
                .ok_or_else(|| TgError::UnknownPeer(chat.into()))?;
            let query = api::messages_get_full_chat(chat_id);
            let result = self.invoke(&query).await?;
            if let Some(users) = result.get_vector("users") {
                crate::peers::ingest_users(self, users);
            }
            let participants = result
                .get_object("full_chat")
                .and_then(|f| f.get_object("participants"))
                .and_then(|p| p.get_vector("participants"))
                .unwrap_or(&[])
                .to_vec();
            return Ok(participants
                .iter()
                .filter_map(Value::as_object)
                .map(|p| {
                    let uid = p.get_i64("user_id").unwrap_or(0);
                    let key = rz_store::tg_peer_key("user", uid);
                    let role = match p.name.as_str() {
                        "chatParticipantCreator" => "creator",
                        "chatParticipantAdmin" => "admin",
                        _ => "member",
                    };
                    let peer = self.store().tg_peer(&key).ok().flatten();
                    TgMember {
                        peer_key: key,
                        display_name: peer.as_ref().and_then(rz_store::TgPeer::display_name),
                        username: peer.and_then(|p| p.username),
                        role: role.into(),
                    }
                })
                .collect());
        }
        // canal/supergrupo
        let channel = self.input_channel_of(chat)?;
        let filter = Object::new("channelParticipantsRecent");
        let query = Object::new("channels.getParticipants")
            .field("channel", channel)
            .field("filter", filter)
            .field("offset", 0)
            .field("limit", 200)
            .field("hash", 0i64);
        let result = self.invoke(&query).await?;
        if let Some(users) = result.get_vector("users") {
            crate::peers::ingest_users(self, users);
        }
        let participants = result.get_vector("participants").unwrap_or(&[]).to_vec();
        Ok(participants
            .iter()
            .filter_map(Value::as_object)
            .map(|p| {
                let uid = p
                    .get_i64("user_id")
                    .or_else(|| {
                        p.get_object("peer")
                            .and_then(|peer| peer.get_i64("user_id"))
                    })
                    .unwrap_or(0);
                let key = rz_store::tg_peer_key("user", uid);
                let role = if p.name.contains("Creator") {
                    "creator"
                } else if p.name.contains("Admin") {
                    "admin"
                } else {
                    "member"
                };
                let peer = self.store().tg_peer(&key).ok().flatten();
                TgMember {
                    peer_key: key,
                    display_name: peer.as_ref().and_then(rz_store::TgPeer::display_name),
                    username: peer.and_then(|p| p.username),
                    role: role.into(),
                }
            })
            .collect())
    }

    /// Adiciona membros a um grupo/canal.
    pub async fn group_add_members(&self, chat: &str, members: &[String]) -> Result<()> {
        let users = self.input_users(members)?;
        if chat.starts_with("tg:chat:") {
            let chat_id: i64 = chat
                .strip_prefix("tg:chat:")
                .and_then(|s| s.parse().ok())
                .ok_or_else(|| TgError::UnknownPeer(chat.into()))?;
            for user in users {
                let query = Object::new("messages.addChatUser")
                    .field("chat_id", chat_id)
                    .field("user_id", user)
                    .field("fwd_limit", 100);
                self.invoke(&query).await?;
            }
        } else {
            let channel = self.input_channel_of(chat)?;
            let query = api::channels_invite_to_channel(channel, users);
            self.invoke(&query).await?;
        }
        Ok(())
    }

    /// Remove um membro (em canal é banimento temporário — padrão do Telegram).
    pub async fn group_remove_member(&self, chat: &str, member: &str) -> Result<()> {
        if chat.starts_with("tg:chat:") {
            let chat_id: i64 = chat
                .strip_prefix("tg:chat:")
                .and_then(|s| s.parse().ok())
                .ok_or_else(|| TgError::UnknownPeer(chat.into()))?;
            let user = self.input_user(member)?;
            let query = Object::new("messages.deleteChatUser")
                .field("chat_id", chat_id)
                .field("user_id", user);
            self.invoke(&query).await?;
            return Ok(());
        }
        let channel = self.input_channel_of(chat)?;
        let user_peer = self.input_peer(member)?;
        let banned = Object::new("chatBannedRights")
            .field("flags", 1)
            .flag("view_messages", true);
        let query = Object::new("channels.editBanned")
            .field("channel", channel)
            .field("participant", user_peer)
            .field("banned_rights", banned);
        self.invoke(&query).await?;
        Ok(())
    }

    /// Renomeia grupo/canal.
    pub async fn group_set_title(&self, chat: &str, title: &str) -> Result<()> {
        if chat.starts_with("tg:chat:") {
            let chat_id: i64 = chat
                .strip_prefix("tg:chat:")
                .and_then(|s| s.parse().ok())
                .ok_or_else(|| TgError::UnknownPeer(chat.into()))?;
            let query = api::messages_edit_chat_title(chat_id, title);
            self.invoke(&query).await?;
        } else {
            let channel = self.input_channel_of(chat)?;
            let query = api::channels_edit_title(channel, title);
            self.invoke(&query).await?;
        }
        let _ = self.store().upsert_chat(chat, Some(title), 0);
        Ok(())
    }

    /// Define a descrição (about) — mesma RPC para chats e canais.
    pub async fn group_set_description(&self, chat: &str, about: &str) -> Result<()> {
        let peer = self.input_peer(chat)?;
        let query = Object::new("messages.editChatAbout")
            .field("peer", peer)
            .field("about", about);
        self.invoke(&query).await?;
        Ok(())
    }

    /// Exporta link de convite `t.me/+...`.
    pub async fn group_invite_link(&self, chat: &str) -> Result<String> {
        let peer = self.input_peer(chat)?;
        let query = api::messages_export_chat_invite(peer);
        let result = self.invoke(&query).await?;
        result
            .get_str("link")
            .map(str::to_string)
            .ok_or_else(|| TgError::Internal("invite sem link".into()))
    }

    /// Sai do grupo/canal.
    pub async fn group_leave(&self, chat: &str) -> Result<()> {
        if chat.starts_with("tg:chat:") {
            let chat_id: i64 = chat
                .strip_prefix("tg:chat:")
                .and_then(|s| s.parse().ok())
                .ok_or_else(|| TgError::UnknownPeer(chat.into()))?;
            let query = Object::new("messages.deleteChatUser")
                .field("chat_id", chat_id)
                .field("user_id", api::input_user_self());
            self.invoke(&query).await?;
        } else {
            let channel = self.input_channel_of(chat)?;
            let query = Object::new("channels.leaveChannel").field("channel", channel);
            self.invoke(&query).await?;
        }
        Ok(())
    }

    /// `inputUser` de um `peer_key` de usuário (ou @username).
    pub(crate) fn input_user(&self, user_key: &str) -> Result<Object> {
        let key = if user_key.starts_with("tg:user:") {
            user_key.to_string()
        } else {
            // tenta resolver como username cacheado
            match self.store().tg_resolve_peer(user_key)? {
                Some(p) => p.peer_key,
                None => return Err(TgError::UnknownPeer(user_key.into())),
            }
        };
        let id: i64 = key
            .strip_prefix("tg:user:")
            .and_then(|s| s.parse().ok())
            .ok_or_else(|| TgError::UnknownPeer(user_key.into()))?;
        let peer = self
            .store()
            .tg_peer(&key)?
            .ok_or_else(|| TgError::UnknownPeer(key.clone()))?;
        let hash = peer
            .access_hash
            .ok_or_else(|| TgError::UnknownPeer(format!("{key} sem access_hash")))?;
        Ok(api::input_user(id, hash))
    }

    fn input_users(&self, members: &[String]) -> Result<Vec<Object>> {
        members.iter().map(|m| self.input_user(m)).collect()
    }
}

/// Canal recém-criado: id vem no vetor chats do updates retornado.
fn channel_key_from_updates(result: &Object) -> Result<String> {
    result
        .get_vector("chats")
        .and_then(|chats| {
            chats.iter().find_map(|c| {
                c.as_object().and_then(|obj| {
                    (obj.name == "channel")
                        .then(|| obj.get_i64("id"))
                        .flatten()
                        .map(|id| rz_store::tg_peer_key("channel", id))
                })
            })
        })
        .ok_or_else(|| TgError::Internal("createChannel sem channel no retorno".into()))
}
