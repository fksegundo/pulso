//! Sincronização inicial: `messages.getDialogs` popula peers/chats e
//! `updates.getState` inicializa os cursores do canal de updates.

use rz_tl::{api, Object};

use crate::error::Result;
use crate::TgClient;

impl TgClient {
    /// Primeira RPC de cada conexão: `invokeWithLayer`+`initConnection`
    /// embrulhando `help.getNearestDc`. Além de negociar a camada, valida a
    /// criptografia da sessão ponta a ponta logo na abertura.
    pub(crate) async fn handshake_api_layer(&self) -> Result<()> {
        let query = Object::new("help.getNearestDc");
        let result = self.invoke_init_once(query).await?;
        tracing::debug!(
            dc = result.get_i32("nearest_dc"),
            this = result.get_i32("this_dc"),
            "camada da api negociada"
        );
        Ok(())
    }

    /// Sincroniza a lista de conversas e os cursores de updates.
    /// Roda uma vez por login e quando o gap de seq exige difference.
    pub async fn sync_dialogs(&self) -> Result<()> {
        // cursores primeiro: marcam o ponto a partir do qual updates valem
        let state = self.invoke(&Object::new("updates.getState")).await?;
        if state.name == "updates.state" {
            let mut sess = self.store().tg_session()?.unwrap_or_default();
            sess.pts = state.get_i64("pts").unwrap_or(sess.pts);
            sess.qts = state.get_i64("qts").unwrap_or(sess.qts);
            sess.seq = state.get_i64("seq").unwrap_or(sess.seq);
            sess.date = state.get_i64("date").unwrap_or(sess.date);
            self.store().save_tg_session(&sess)?;
        }

        // diálogos em páginas — a primeira página já cobre o uso comum
        let query = api::messages_get_dialogs(api::input_peer_empty(), 100);
        let result = self.invoke(&query).await?;
        if let Some(users) = result.get_vector("users") {
            crate::peers::ingest_users(self, users);
        }
        if let Some(chats) = result.get_vector("chats") {
            crate::peers::ingest_chats(self, chats);
        }
        if let Some(dialogs) = result.get_vector("dialogs") {
            let mut count = 0;
            for d in dialogs {
                let Some(dialog) = d.as_object() else {
                    continue;
                };
                let Some(peer) = dialog.get_object("peer") else {
                    continue;
                };
                let key = crate::updates::peer_key_of(peer);
                if key.is_empty() {
                    continue;
                }
                let unread = dialog.get_i64("unread_count").unwrap_or(0).max(0) as u32;
                let _ = self.store().upsert_chat(&key, None, 0);
                let _ = self.store().chat_set_unread(&key, unread);
                let _ = self
                    .store()
                    .chat_set_pinned(&key, dialog.bool_field("pinned"));
                if let Some(ns) = dialog.get_object("notify_settings") {
                    let mute_until = ns.get_i64("mute_until").unwrap_or(0);
                    let _ = self.store().chat_set_mute(&key, mute_until);
                }
                count += 1;
            }
            tracing::info!(count, "diálogos sincronizados");
        }
        // última mensagem de cada diálogo enriquece a lista (preview/ts)
        if let Some(msgs) = result.get_vector("messages") {
            crate::peers::ingest_message_objects(self, msgs, "");
        }
        Ok(())
    }
}

/// inputPeerEmpty existe no schema mas não tinha atalho — validar presença.
#[cfg(test)]
mod tests {
    #[test]
    fn input_peer_empty_no_schema() {
        let schema = rz_tl::schema();
        assert!(
            schema.constructor("inputPeerEmpty").is_some(),
            "inputPeerEmpty precisa existir no schema"
        );
    }
}
