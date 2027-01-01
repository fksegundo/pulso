//! History sync: baixa, descompacta e importa conversas e mensagens que o
//! telefone envia após o pareamento. Também trata pushnames e mapeamentos LID.

use prost::Message as _;
use rz_proto::whatsapp as wa;
use rz_store::StoredMessage;
use std::io::Read as _;

/// o blob é zlib (limitado a 64 MiB contra zip bombs)
const MAX_HISTORY_BYTES: usize = 64 * 1024 * 1024;

use crate::error::{ClientError, Result};
use crate::media::{download_media, MediaType};
use crate::{Client, Event};

/// Processa uma notificação de history sync vinda numa protocol message.
pub async fn handle_history_sync_notification(
    client: &Client,
    notif: &wa::message::HistorySyncNotification,
) -> Result<()> {
    let data = if let Some(inline) = &notif.initial_hist_bootstrap_inline_payload {
        inline.clone()
    } else {
        let direct_path = notif
            .direct_path
            .clone()
            .ok_or_else(|| ClientError::Internal("history sync sem direct_path".into()))?;
        download_media(
            client,
            &direct_path,
            MediaType::History,
            notif.media_key.as_deref().unwrap_or(&[]),
            notif.file_enc_sha256.as_deref().unwrap_or(&[]),
            notif.file_sha256.as_deref().unwrap_or(&[]),
        )
        .await?
    };

    let decoder = flate2::read::ZlibDecoder::new(data.as_slice());
    let mut raw = Vec::new();
    decoder
        .take((MAX_HISTORY_BYTES as u64) + 1)
        .read_to_end(&mut raw)
        .map_err(|e| ClientError::Internal(format!("zlib history: {e}")))?;
    if raw.len() > MAX_HISTORY_BYTES {
        return Err(ClientError::Internal(
            "history sync excede limite de descompressão".into(),
        ));
    }
    let history = wa::HistorySync::decode(raw.as_slice()).map_err(|_| ClientError::ProtoDecode)?;

    let chunk = history.chunk_order.unwrap_or(0);
    let progress = history.progress.unwrap_or(0);
    let sync_type = history.sync_type.unwrap_or(0);
    tracing::info!(
        "history sync tipo={sync_type} chunk={chunk} progresso={progress}% conversas={}",
        history.conversations.len()
    );

    import_history(client, &history);
    client.emit(Event::HistorySyncProgress {
        chunk,
        total: progress,
    });
    Ok(())
}

fn import_history(client: &Client, history: &wa::HistorySync) {
    let store = client.store();

    // salt NCT (campo 19): base do cstoken anti-spam exigido em DMs
    if let Some(salt) = &history.nct_salt {
        tracing::info!("history sync: NCT salt capturado ({} bytes)", salt.len());
        let _ = store.kv_set("nct_salt", salt);
    }

    // mapeamentos PN→LID históricos
    for mapping in &history.phone_number_to_lid_mappings {
        if let (Some(pn), Some(lid)) = (&mapping.pn_jid, &mapping.lid_jid) {
            let pn_user = pn.split('@').next().unwrap_or(pn);
            let lid_user = lid.split('@').next().unwrap_or(lid);
            let _ = store.save_lid_mapping(pn_user, lid_user);
        }
    }

    for conv in &history.conversations {
        let Some(chat_jid) = conv.new_jid.as_ref().or(conv.id.as_ref()) else {
            continue;
        };
        // tctoken da conversa (whatsmeow storeHistoricalMessageSecrets):
        // a prova anti-spam emitida pelo servidor para esse contato
        if let Some(token) = &conv.tc_token {
            let user = chat_jid.split('@').next().unwrap_or(chat_jid);
            let lid_user = if chat_jid.ends_with("@lid") {
                user.to_string()
            } else {
                store
                    .lid_for_pn(user)
                    .ok()
                    .flatten()
                    .unwrap_or_else(|| user.to_string())
            };
            let ts = conv.tc_token_timestamp.unwrap_or(0) as i64;
            tracing::info!(
                "tctoken de {lid_user} via history sync ({} bytes)",
                token.len()
            );
            let _ = store.kv_set(&format!("tctoken:{lid_user}"), token);
            let _ = store.kv_set(&format!("tctoken_ts:{lid_user}"), ts.to_string().as_bytes());
        }
        tracing::debug!("importando conversa: {} msgs", conv.messages.len());
        let name = conv.display_name.as_deref().or(conv.name.as_deref());
        let mut best_ts = conv
            .last_msg_timestamp
            .or(conv.conversation_timestamp)
            .unwrap_or(0) as i64;

        for entry in &conv.messages {
            let Some(wmi) = &entry.message else { continue };
            let Some(key) = &wmi.key else { continue };
            let msg_id = key.id.clone().unwrap_or_default();
            if msg_id.is_empty() {
                continue;
            }
            let remote_jid = key.remote_jid.clone().unwrap_or_else(|| chat_jid.clone());
            let from_me = key.from_me.unwrap_or(false);
            let sender = if from_me {
                client.device().jid.unwrap_or_else(|| "me".into())
            } else {
                key.participant
                    .clone()
                    .or_else(|| wmi.participant.clone())
                    .unwrap_or_else(|| remote_jid.clone())
            };
            let ts = wmi.message_timestamp.unwrap_or(0) as i64;
            if ts > best_ts {
                best_ts = ts;
            }
            let (kind, body) = wmi.message.as_ref().map_or_else(
                || ("other".into(), None),
                |m| {
                    let kind = crate::message::detect_content_type(m);
                    let body = crate::message::extract_text(m);
                    (kind, body)
                },
            );
            let raw = wmi.message.as_ref().map(prost::Message::encode_to_vec);
            let stored = StoredMessage {
                chat_jid: remote_jid,
                msg_id,
                sender,
                ts,
                from_me,
                kind,
                body,
                raw,
                media_path: None,
                status: if from_me {
                    "sent".into()
                } else {
                    String::new()
                },
                quoted_id: None,
                quoted_body: None,
                reactions: None,
            };
            let _ = store.insert_message(&stored);
        }
        let _ = store.upsert_chat(chat_jid, name, best_ts);
        if let Some(unread) = conv.unread_count {
            let _ = store.chat_set_unread(chat_jid, unread);
        }
    }

    // status / stories ativos vindos no HistorySync (statusV3Messages)
    if !history.status_v3_messages.is_empty() {
        tracing::info!(
            "history sync: importando {} status(es)",
            history.status_v3_messages.len()
        );
        for wmi in &history.status_v3_messages {
            let Some(key) = &wmi.key else { continue };
            let msg_id = key.id.clone().unwrap_or_default();
            if msg_id.is_empty() {
                continue;
            }
            let from_me = key.from_me.unwrap_or(false);
            let sender = if from_me {
                client.device().jid.unwrap_or_else(|| "me".into())
            } else {
                key.participant
                    .clone()
                    .or_else(|| wmi.participant.clone())
                    .unwrap_or_default()
            };
            let ts = wmi.message_timestamp.unwrap_or(0) as i64;
            let (kind, body) = wmi.message.as_ref().map_or_else(
                || ("other".into(), None),
                |m| {
                    let kind = crate::message::detect_content_type(m);
                    let body = crate::message::extract_text(m);
                    (kind, body)
                },
            );
            let raw = wmi.message.as_ref().map(prost::Message::encode_to_vec);
            let stored = StoredMessage {
                chat_jid: "status@broadcast".into(),
                msg_id,
                sender,
                ts,
                from_me,
                kind,
                body,
                raw,
                media_path: None,
                status: if from_me {
                    "sent".into()
                } else {
                    String::new()
                },
                quoted_id: None,
                quoted_body: None,
                reactions: None,
            };
            let _ = store.insert_message(&stored);
        }
    }

    // pushnames alimentam os nomes dos contatos — indexados por usuário
    // para a resolução de remetentes, não só pelo chat
    for push in &history.pushnames {
        if let (Some(jid), Some(name)) = (&push.id, &push.pushname) {
            let user = jid.split('@').next().unwrap_or(jid);
            let _ = store.save_pushname(user, name);
            let _ = store.upsert_chat(jid, Some(name), 0);
        }
    }
}

/// Pede ao telefone as mensagens anteriores a uma mensagem conhecida —
/// history sync sob demanda. A resposta chega como `HistorySync` comum
/// (tipo `ON_DEMAND`) e passa pelo mesmo pipeline de importação.
pub async fn request_history_on_demand(
    client: &Client,
    chat_jid: &str,
    oldest_msg_id: &str,
    oldest_from_me: bool,
    oldest_ts_seconds: i64,
    count: i32,
) -> Result<()> {
    use rz_proto::whatsapp::message::peer_data_operation_request_message as pdo;
    use rz_proto::whatsapp::message::PeerDataOperationRequestMessage as Pdo;
    let message = wa::Message {
        protocol_message: Some(Box::new(wa::message::ProtocolMessage {
            r#type: Some(16), // PEER_DATA_OPERATION_REQUEST_MESSAGE
            peer_data_operation_request_message: Some(Pdo {
                peer_data_operation_request_type: Some(3), // HISTORY_SYNC_ON_DEMAND
                history_sync_on_demand_request: Some(pdo::HistorySyncOnDemandRequest {
                    chat_jid: Some(chat_jid.to_string()),
                    oldest_msg_id: Some(oldest_msg_id.to_string()),
                    oldest_msg_from_me: Some(oldest_from_me),
                    on_demand_msg_count: Some(count),
                    // apesar do nome, o campo leva segundos, não ms
                    oldest_msg_timestamp_ms: Some(oldest_ts_seconds),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        })),
        ..Default::default()
    };
    crate::message::send_peer_message_attrs(client, &message, true, true)
        .await
        .map(|_| ())
}

/// Dispara backfill automático uma única vez por conversa.
///
/// Se o chat tem poucas mensagens, pede ao telefone as 50 anteriores à
/// mais antiga. Semântica de falha é leve — no pior caso nada chega e
/// seguimos sem.
pub fn maybe_request_backfill(client: &Client, chat_jid: &str) {
    if chat_jid.ends_with("@g.us") || chat_jid.ends_with("@broadcast") {
        return; // grupos: histórico de membros novos não existe no telefone dos outros
    }
    let store = client.store();
    let marker = format!("backfill:{chat_jid}");
    if store.kv_get(&marker).ok().flatten().is_some() {
        return;
    }
    let Ok(msgs) = store.messages_for_chat(chat_jid, 40, None) else {
        return;
    };
    if msgs.len() >= 30 || msgs.is_empty() {
        return; // já temos massa suficiente, ou nem âncora existe ainda
    }
    // mensagens vêm em ordem reversa — a última é a mais antiga
    let Some(oldest) = msgs.last() else { return };
    let client2 = client.clone();
    let store2 = client.store().clone();
    let chat = chat_jid.to_string();
    let mid = oldest.msg_id.clone();
    let fm = oldest.from_me;
    let ts = oldest.ts;
    tokio::spawn(async move {
        tracing::info!("pedindo backfill de {chat} âncora={mid}");
        match request_history_on_demand(&client2, &chat, &mid, fm, ts, 50).await {
            Ok(()) => {
                let _ = store2.kv_set(&marker, b"1");
            }
            Err(e) => tracing::warn!("backfill de {chat} falhou: {e}"),
        }
    });
}

/// Recibo de protocolo: avisa o telefone que o history sync chegou.
pub async fn send_protocol_receipt(client: &Client, id: &str, receipt_type: &str) -> Result<()> {
    let own_jid = client.device().jid.unwrap_or_default();
    let jid: rz_binary::Jid = own_jid
        .parse()
        .map_err(|_| ClientError::Internal("jid próprio".into()))?;
    let node = rz_binary::Node::new("receipt")
        .attr("id", id)
        .attr("type", receipt_type)
        .attr("to", rz_binary::NodeValue::Jid(jid.to_non_ad()));
    client.send_node(&node).await
}
