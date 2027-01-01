//! Recuperação de lacunas do canal de updates.
//!
//! O Telegram garante entrega ordenada por seq/pts, mas não reenvia o que já
//! foi reconhecido: se o cliente fica offline ou perde um envelope, a lacuna
//! se detecta pela descontinuidade e se recompõe com `updates.getDifference`.
//! Sem isso, mensagens de grupos silenciosamente nunca chegam.

use rz_tl::{Object, Value};

use crate::error::Result;
use crate::TgClient;

impl TgClient {
    /// Detecta descontinuidade de seq no envelope e dispara recuperação.
    /// Chamado pelo processador de updates a cada envelope completo.
    pub(crate) fn check_seq_gap(&self, seq_start: i64, seq_end: i64) -> bool {
        let Ok(Some(sess)) = self.store().tg_session() else {
            return false;
        };
        // seq 0/0 é envelope fora de ordem comum (updateShort não tem seq)
        if seq_start == 0 {
            return false;
        }
        sess.seq != 0 && seq_start != sess.seq + 1 && seq_end > sess.seq
    }

    /// Recupera a diferença entre os cursores locais e o estado do servidor.
    /// Recursivo enquanto o servidor devolver `differenceSlice`.
    pub async fn recover_difference(&self) -> Result<()> {
        let sess = self.store().tg_session()?.unwrap_or_default();
        let query = Object::new("updates.getDifference")
            .field("pts", sess.pts as i32)
            .field("date", sess.date)
            .field("qts", sess.qts as i32);
        let result = self.invoke(&query).await?;
        match result.name.as_str() {
            "updates.differenceEmpty" => {
                let mut sess = self.store().tg_session()?.unwrap_or_default();
                sess.date = result.get_i64("date").unwrap_or(sess.date);
                sess.seq = result.get_i64("seq").unwrap_or(sess.seq);
                self.store().save_tg_session(&sess)?;
                Ok(())
            }
            "updates.difference" | "updates.differenceSlice" => {
                if let Some(users) = result.get_vector("users") {
                    crate::peers::ingest_users(self, users);
                }
                if let Some(chats) = result.get_vector("chats") {
                    crate::peers::ingest_chats(self, chats);
                }
                if let Some(messages) = result.get_vector("new_messages") {
                    crate::peers::ingest_message_objects(self, messages, "");
                }
                if let Some(updates) = result.get_vector("other_updates") {
                    for u in updates.iter().cloned() {
                        if let Value::Object(obj) = u {
                            crate::updates::process_update_pub(self, &obj);
                        }
                    }
                }
                let state = result
                    .get_object("state")
                    .or_else(|| result.get_object("intermediate_state"));
                if let Some(state) = state {
                    let mut sess = self.store().tg_session()?.unwrap_or_default();
                    sess.pts = state.get_i64("pts").unwrap_or(sess.pts);
                    sess.qts = state.get_i64("qts").unwrap_or(sess.qts);
                    sess.seq = state.get_i64("seq").unwrap_or(sess.seq);
                    sess.date = state.get_i64("date").unwrap_or(sess.date);
                    self.store().save_tg_session(&sess)?;
                }
                if result.name == "updates.differenceSlice" {
                    // ainda há mais — busca recursiva até esgotar
                    return Box::pin(self.recover_difference()).await;
                }
                Ok(())
            }
            "updates.differenceTooLong" => {
                // lacuna grande demais: ressincroniza tudo do zero
                tracing::info!("differenceTooLong — ressincronizando diálogos");
                self.sync_dialogs().await
            }
            other => Err(crate::error::TgError::Internal(format!(
                "getDifference inesperado: {other}"
            ))),
        }
    }
}
