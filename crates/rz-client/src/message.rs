//! Recebimento e envio de mensagens: descriptografia pkmsg/msg/skmsg,
//! distribuição de sender keys, fanout por dispositivo e recibos.

use sha2::Digest as _;
use std::fmt::Write as _;
use std::sync::Arc;

use prost::Message as _;
use rz_binary::{Jid, Node, NodeValue};
use rz_proto::whatsapp as wa;

use crate::error::{ClientError, Result};
use crate::prekey::{fetch_prekeys, PreKeyBundle};
use crate::{Client, Event, Shared};

/// Mensagem descriptografada pronta para a interface.
#[derive(Clone, Debug)]
pub struct IncomingMessage {
    pub chat: String,
    pub sender: String,
    pub id: String,
    pub timestamp: u64,
    pub from_me: bool,
    /// Texto simples quando for mensagem de texto.
    pub text: Option<String>,
    /// O protobuf completo para a interface extrair mídia, reações etc.
    pub raw: wa::Message,
    /// Tipo de conteúdo derivado ("text", "image", ...).
    pub content_type: String,
}

#[derive(Clone, Debug)]
pub struct UndecryptableInfo {
    pub chat: String,
    pub sender: String,
    pub id: String,
    pub reason: String,
}

// ---------- padding ----------

pub fn pad_message(plaintext: &[u8]) -> Vec<u8> {
    let mut pad = [0u8; 1];
    #[allow(clippy::expect_used)]
    getrandom::fill(&mut pad).expect("rng");
    pad[0] &= 0xF;
    if pad[0] == 0 {
        pad[0] = 0xF;
    }
    let mut out = plaintext.to_vec();
    out.extend(std::iter::repeat_n(pad[0], pad[0] as usize));
    out
}

pub fn unpad_message(plaintext: &[u8], version: u32) -> Result<Vec<u8>> {
    if version == 3 {
        return Ok(plaintext.to_vec());
    }
    if plaintext.is_empty() {
        return Err(ClientError::Internal("plaintext vazio".into()));
    }
    let last = plaintext[plaintext.len() - 1];
    let pad_len = last as usize;
    if pad_len == 0 || pad_len > plaintext.len() {
        return Err(ClientError::Internal("padding inválido".into()));
    }
    if !plaintext[plaintext.len() - pad_len..]
        .iter()
        .all(|&b| b == last)
    {
        return Err(ClientError::Internal("padding inconsistente".into()));
    }
    Ok(plaintext[..plaintext.len() - pad_len].to_vec())
}

// ---------- recebimento ----------

pub(crate) async fn handle_message_node(shared: Arc<Shared>, node: Node) {
    let client = Client::from_shared(shared);
    if let Err(e) = process_message(&client, &node).await {
        tracing::warn!("erro ao processar mensagem: {e}");
    }
}

pub(crate) struct MessageMeta {
    chat: Jid,
    sender: Jid,
    sender_alt: Option<Jid>,
    id: String,
    timestamp: u64,
    from_me: bool,
    is_group: bool,
}

fn parse_meta(client: &Client, node: &Node) -> Result<MessageMeta> {
    let from = node
        .attr_jid("from")
        .ok_or_else(|| ClientError::Internal("mensagem sem from".into()))?;
    let participant = node.attr_jid("participant");
    let recipient = node.attr_jid("recipient");
    let is_group = from.is_group();
    let sender = participant.or(recipient).unwrap_or_else(|| from.clone());
    // o par PN↔LID do remetente: em grupos participant_pn/participant_lid,
    // em DMs sender_pn/sender_lid. o atributo pode vir sem device — herda
    // do remetente (whatsmeow: SenderAlt.Device = Sender.Device)
    let sender_alt = node
        .attr_jid("participant_pn")
        .or_else(|| node.attr_jid("participant_lid"))
        .or_else(|| node.attr_jid("sender_pn"))
        .or_else(|| node.attr_jid("sender_lid"))
        .map(|alt| {
            if alt.device == 0 {
                alt.with_device(sender.device)
            } else {
                alt
            }
        });
    let id = node.attr_string("id").unwrap_or_default();
    let timestamp = node
        .attr_string("t")
        .and_then(|t| t.parse::<u64>().ok())
        .unwrap_or(0);
    // from_me: mensagem veio do nosso próprio usuário (outro dispositivo
    // nosso mandando — chega como cópia DSM). compara PN e LID próprios
    let device = client.device();
    let own_user = device
        .jid
        .as_deref()
        .and_then(|j| j.split('@').next())
        .and_then(|u| u.split(':').next())
        .unwrap_or_default();
    let own_lid_user = device
        .lid
        .as_deref()
        .and_then(|j| j.split('@').next())
        .and_then(|u| u.split(':').next())
        .unwrap_or_default();
    let from_user = from.user.clone();
    let sender_user = sender.user.clone();
    let from_me = (!own_user.is_empty() && (from_user == own_user || from_user == own_lid_user))
        || (!own_user.is_empty() && (sender_user == own_user || sender_user == own_lid_user));
    // o par PN↔LID do remetente é evidência direta de mapeamento — aprende
    // aqui em vez de depender só do usync/history sync
    if let Some(alt) = &sender_alt {
        let (pn, lid) = if sender.is_lid() && alt.server == rz_binary::SERVER_USER {
            (Some(alt.user.as_str()), Some(sender.user.as_str()))
        } else if sender.server == rz_binary::SERVER_USER && alt.is_lid() {
            (Some(sender.user.as_str()), Some(alt.user.as_str()))
        } else {
            (None, None)
        };
        if let (Some(pn), Some(lid)) = (pn, lid) {
            let _ = client.store().save_lid_mapping(pn, lid);
        }
    }
    // a conversa é sempre a forma canônica sem dispositivo — mensagens do
    // mesmo contato chegam de vários devices dele e não podem fragmentar
    // a conversa (whatsmeow: source.Chat = from.ToNonAD()). em DM de PN
    // com mapeamento conhecido, converge para o chat LID.
    let chat = if is_group {
        from.to_non_ad()
    } else {
        let canon = canonical_chat_jid(client, &from);
        canon.parse().unwrap_or_else(|_| from.to_non_ad())
    };
    Ok(MessageMeta {
        chat,
        sender,
        sender_alt,
        id,
        timestamp,
        from_me,
        is_group,
    })
}

async fn process_message(client: &Client, node: &Node) -> Result<()> {
    let meta = parse_meta(client, node)?;
    tracing::debug!(
        "processando mensagem {} de {} tipo-cat {:?}/{:?}",
        meta.id,
        meta.sender,
        node.attr_string("type"),
        node.attr_string("category"),
    );
    // pushname vem no atributo notify — melhor fonte de nomes que temos
    // antes do appstate/history sync
    if let Some(notify) = node.attr_string("notify") {
        if !notify.is_empty() {
            let sender_num = meta.sender.user.clone();
            let _ = client.store().save_pushname(&sender_num, &notify);
            // em DM, o nome da conversa é o pushname do remetente (nunca em status@broadcast)
            if !meta.is_group && !meta.from_me && meta.chat.server != "broadcast" {
                let _ = client.store().upsert_chat(
                    &meta.chat.to_string(),
                    Some(&notify),
                    meta.timestamp as i64,
                );
            }
        }
    }
    // em grupos, garante o assunto como nome da conversa (uma vez)
    if meta.is_group {
        maybe_fetch_group_subject(client, &meta.chat);
    }
    let enc_children: Vec<&Node> = node
        .child_nodes()
        .iter()
        .filter(|c| c.tag == "enc")
        .collect();
    if enc_children.is_empty() {
        // Canais do WhatsApp (@newsletter) chegam em <plaintext> sem criptografia E2E
        if meta.chat.server == "newsletter" {
            if let Some(pt) = node.get_child("plaintext").and_then(Node::content_bytes) {
                if let Err(e) = ingest_newsletter_message(
                    client,
                    &meta.chat.to_string(),
                    &meta.id,
                    meta.timestamp,
                    pt,
                    true,
                ) {
                    tracing::debug!("falha ao ingerir mensagem de canal {}: {e}", meta.id);
                }
            }
        }
        // mensagem/status sem conteúdo cifrado (unavailable, revogação, etc.):
        // sempre enviar ack para não travar a fila offline do servidor
        tracing::debug!(
            "mensagem {} sem enc — filhos: {:?}",
            meta.id,
            node.child_nodes()
                .iter()
                .map(|c| c.tag.as_str())
                .collect::<Vec<_>>()
        );
        send_message_ack(client, node, &meta).await;
        return Ok(());
    }

    let encryption_jid = encryption_identity(client, &meta);

    let mut decrypted_any = false;
    let mut last_error: Option<ClientError> = None;
    for enc in enc_children {
        let Some(enc_type) = enc.attr_string("type") else {
            continue;
        };
        let version = enc
            .attr_string("v")
            .and_then(|v| v.parse::<u32>().ok())
            .unwrap_or(2);
        let result = match enc_type.as_str() {
            "pkmsg" | "msg" => decrypt_dm(client, enc, &encryption_jid, enc_type == "pkmsg").await,
            "skmsg" if meta.is_group || meta.chat.server == "broadcast" => {
                decrypt_group(client, enc, &encryption_jid, &meta.chat).await
            }
            other => {
                tracing::debug!("enc type não suportado: {other}");
                continue;
            }
        };
        match result {
            Ok(plaintext) => {
                decrypted_any = true;
                if let Err(e) = handle_plaintext(client, &meta, &plaintext, version, node).await {
                    tracing::warn!("falha ao tratar plaintext: {e}");
                }
            }
            Err(e) => {
                tracing::debug!("falha decrypt {}: {e}", meta.id);
                if e.to_string().contains("duplicada") {
                    // reentrega de mensagem já processada — ratchet íntegro,
                    // só falta de novidade. não é erro de verdade.
                    tracing::trace!("duplicata ignorada: {} de {}", meta.id, meta.sender);
                    decrypted_any = true; // evita evento de falha espúrio
                } else {
                    tracing::warn!(
                        "falha ao descriptografar {} de {}: {e} | nó: {node:?}",
                        meta.id,
                        meta.sender
                    );
                    last_error = Some(e);
                }
            }
        }
    }

    if !decrypted_any {
        if let Some(e) = last_error {
            client.emit(Event::Undecryptable(Box::new(UndecryptableInfo {
                chat: meta.chat.to_string(),
                sender: meta.sender.to_string(),
                id: meta.id.clone(),
                reason: e.to_string(),
            })));
            // pede reenvio ao remetente — é assim que sessões quebradas se curam
            let count = {
                let mut counts = client
                    .shared()
                    .retry_counts
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let c = counts.entry(meta.id.clone()).or_insert(0);
                *c += 1;
                *c
            };
            if count >= 5 {
                // retries esgotados: a cura definitiva é o nosso primário
                // reenviar o conteúdo — ele tem o histórico íntegro
                if let Err(e2) = send_unavailable_request(client, &meta).await {
                    tracing::warn!("falha no placeholder-resend: {e2}");
                }
            } else if let Err(e2) = send_retry_receipt(client, node, &meta, count).await {
                tracing::warn!("falha ao mandar retry receipt: {e2}");
            }
        }
    }
    send_message_ack(client, node, &meta).await;
    // recibo de entrega: é o que faz o ✓✓ aparecer para quem mandou.
    // o ack é transporte (servidor para de reentregar); o receipt é
    // aplicação (propaga "entregue" para os aparelhos do remetente)
    if decrypted_any {
        send_delivery_receipt(client, node, &meta).await;
    }
    Ok(())
}

/// Recibo de entrega pós-descriptografia — whatsmeow sendMessageReceipt.
/// type: "sender" para cópias nossas, "`peer_msg`" para peer messages;
/// mensagens de outros não levam type quando estamos ativos.
async fn send_delivery_receipt(client: &Client, node: &Node, meta: &MessageMeta) {
    let mut receipt = Node::new("receipt").attr("id", meta.id.clone());
    if let Some(from) = node.get_attr("from") {
        receipt = receipt.attr("to", from.clone());
    } else {
        receipt = receipt.attr("to", NodeValue::Jid(meta.chat.clone()));
    }
    if let Some(participant) = node.get_attr("participant") {
        receipt = receipt.attr("participant", participant.clone());
    }
    if let Some(recipient) = node.get_attr("recipient") {
        receipt = receipt.attr("recipient", recipient.clone());
    }
    if meta.from_me {
        let msg_type = node.attr_string("type").unwrap_or_default();
        if msg_type == "peer_msg" {
            receipt = receipt.attr("type", "peer_msg");
        } else {
            receipt = receipt.attr("type", "sender");
        }
    }
    let _ = client.send_node(&receipt).await;
}

async fn send_message_ack(client: &Client, node: &Node, meta: &MessageMeta) {
    // formato whatsmeow receipt.go: class é a TAG do nó original e `to` é
    // o `from` VERBATIM (com sufixo de dispositivo) — valores copiados crus.
    // Qualquer reescrita aqui faz o servidor não casar o ack e reentregar
    // a mensagem a cada reconexão.
    let mut ack = Node::new("ack")
        .attr("class", node.tag.clone())
        .attr("id", meta.id.clone());
    if let Some(from) = node.get_attr("from") {
        ack = ack.attr("to", from.clone());
    } else {
        ack = ack.attr("to", NodeValue::Jid(meta.chat.clone()));
    }
    if let Some(participant) = node.get_attr("participant") {
        ack = ack.attr("participant", participant.clone());
    } else if meta.is_group {
        ack = ack.attr("participant", NodeValue::Jid(meta.sender.clone()));
    }
    if let Some(recipient) = node.get_attr("recipient") {
        ack = ack.attr("recipient", recipient.clone());
    }
    // o whatsmeow copia o type em nós que não são message — o servidor
    // casa o ack por (class, id, type) e reentrega se não bater
    if node.tag != "message" {
        if let Some(t) = node.get_attr("type") {
            ack = ack.attr("type", t.clone());
        }
    }
    let _ = client.send_node(&ack).await;
}

/// Ingere uma mensagem de canal do `WhatsApp` (`@newsletter`), recebida em
/// `<plaintext>` (ao vivo ou via histórico `GetNewsletterMessages`).
pub(crate) fn ingest_newsletter_message(
    client: &Client,
    chat_jid: &str,
    msg_id: &str,
    ts: u64,
    plaintext: &[u8],
    emit_event: bool,
) -> Result<bool> {
    let msg = wa::Message::decode(plaintext)
        .or_else(|_| {
            unpad_message(plaintext, 2)
                .ok()
                .and_then(|u| wa::Message::decode(u.as_slice()).ok())
                .ok_or(ClientError::ProtoDecode)
        })
        .map_err(|_| ClientError::ProtoDecode)?;
    let text = extract_text(&msg);
    let content_type = detect_content_type(&msg);
    let media = extract_media_info(&msg);
    if text.is_none() && media.is_none() && matches!(content_type.as_str(), "other" | "text") {
        return Ok(false);
    }
    let raw_bytes = msg.encode_to_vec();
    let (quoted_id, quoted_body) = extract_quote(&msg);
    let stored = rz_store::StoredMessage {
        chat_jid: chat_jid.to_string(),
        msg_id: msg_id.to_string(),
        sender: chat_jid.to_string(),
        ts: ts as i64,
        from_me: false,
        kind: content_type.clone(),
        body: text.clone(),
        raw: Some(raw_bytes),
        media_path: None,
        status: String::new(),
        quoted_id,
        quoted_body,
        reactions: None,
    };
    let _ = client.store().insert_message(&stored);
    let _ = client.store().upsert_chat(chat_jid, None, ts as i64);

    if client.auto_download_media() {
        if let Some(info) = media {
            let client2 = client.clone();
            let id_owned = msg_id.to_string();
            let chat_owned = chat_jid.to_string();
            tokio::spawn(async move {
                if let Ok(path) = download_message_media(&client2, &info, &id_owned).await {
                    let _ = client2.store().message_set_media_path(&id_owned, &path);
                    client2.emit(Event::MediaReady {
                        chat: chat_owned,
                        id: id_owned,
                        path,
                    });
                }
            });
        }
    }

    if emit_event {
        client.emit(Event::Message(Box::new(IncomingMessage {
            chat: chat_jid.to_string(),
            sender: chat_jid.to_string(),
            id: msg_id.to_string(),
            timestamp: ts,
            from_me: false,
            text,
            content_type,
            raw: msg,
        })));
    }
    Ok(true)
}

/// Descriptografa o conteúdo e despacha conforme o tipo de mensagem.
async fn handle_plaintext(
    client: &Client,
    meta: &MessageMeta,
    plaintext: &[u8],
    version: u32,
    _node: &Node,
) -> Result<()> {
    let unpadded = unpad_message(plaintext, version)?;
    let mut msg = wa::Message::decode(unpadded.as_slice()).map_err(|_| ClientError::ProtoDecode)?;

    // ordem canônica do whatsmeow (processProtocolParts + UnwrapRaw):
    // 1) peel de DSM — cópias das nossas mensagens: conteúdo real aninhado
    //    em device_sent_message.message, conversa verdadeira no destinatário
    let mut real_chat = meta.chat.to_string();
    if let Some(dsm) = msg.device_sent_message.take() {
        if let Some(dest) = dsm.destination_jid {
            real_chat = dest;
        }
        if let Some(inner) = dsm.message {
            msg = *inner;
        }
    }

    // 2) SKDM depois do peel de DSM — pode vir sozinho ou piggyback,
    //    inclusive dentro de cópias nossas de mensagens de grupo
    if let Some(skdm) = msg.sender_key_distribution_message.clone() {
        handle_skdm(client, meta, &skdm).await?;
    }

    // 3) edições chegam embrulhadas em edited_message com o protocolo dentro
    if let Some(ed) = msg.edited_message.take() {
        if let Some(inner) = ed.message {
            msg = *inner;
        }
    }

    // 4) protocolo: top-level, dentro de edited (edições) ou de ephemeral
    //    (whatsapp diz que não acontece, mas o check é de graça)
    let unwrapped_for_proto = unwrap_message(&msg);
    if let Some(protocol) = unwrapped_for_proto.protocol_message.clone() {
        handle_protocol_message(client, meta, &protocol, &real_chat);
        return Ok(());
    }

    // reações são anotações de outras mensagens, não mensagens próprias
    if let Some(reaction) = unwrap_message(&msg).reaction_message.as_ref() {
        if let Some(key) = &reaction.key {
            if let Some(target) = &key.id {
                let emoji = reaction.text.clone().unwrap_or_default();
                let _ =
                    client
                        .store()
                        .message_set_reaction(target, &meta.sender.to_string(), &emoji);
                client.emit(Event::Reaction {
                    chat: real_chat.clone(),
                    target_msg_id: target.clone(),
                    sender: meta.sender.to_string(),
                    emoji,
                });
            }
        }
        return Ok(());
    }

    let text = extract_text(&msg);
    let content_type = detect_content_type(&msg);
    // sem texto, sem mídia e sem tipo conhecido: era só skdm ou camada
    // vazia — não vira mensagem fantasma na conversa
    if text.is_none()
        && extract_media_info(&msg).is_none()
        && matches!(content_type.as_str(), "other" | "text")
    {
        tracing::debug!("mensagem {} sem conteúdo visível — ignorada", meta.id);
        return Ok(());
    }
    // persiste antes de emitir — a UI confia no banco, não na memória
    let raw_bytes = msg.encode_to_vec();
    let media = extract_media_info(&msg);
    let sticker_audio = extract_sticker_audio_info(&msg);
    let (quoted_id, quoted_body) = extract_quote(&msg);
    let stored = rz_store::StoredMessage {
        chat_jid: real_chat.clone(),
        msg_id: meta.id.clone(),
        sender: meta.sender.to_string(),
        ts: meta.timestamp as i64,
        from_me: meta.from_me,
        kind: content_type.clone(),
        body: text.clone(),
        raw: Some(raw_bytes),
        media_path: None,
        status: if meta.from_me {
            "sent".into()
        } else {
            String::new()
        },
        quoted_id,
        quoted_body,
        reactions: None,
    };
    if let Err(e) = client.store().insert_message(&stored) {
        tracing::warn!("falha ao persistir mensagem {}: {e}", meta.id);
    }
    // thumbnail embutido de vídeo: grava na hora — a bolha mostra o
    // preview mesmo antes do download do arquivo inteiro terminar
    if let Some(video) = unwrap_message(&msg).video_message.as_ref() {
        if let Some(thumb) = video.jpeg_thumbnail.as_ref() {
            if !thumb.is_empty() {
                let dir = client.media_dir().to_path_buf();
                let _ = ensure_private_media_dir(&dir);
                let safe_id = sanitize_filename_stem(&meta.id);
                let thumb_path = dir.join(format!("{safe_id}.thumb.jpg"));
                if std::fs::write(&thumb_path, thumb).is_ok() {
                    restrict_media_file(&thumb_path);
                }
            }
        }
    }
    // download da mídia em background — respeita configuração de auto-download
    if client.auto_download_media() {
        if let Some(info) = media {
            let client2 = client.clone();
            let msg_id = meta.id.clone();
            let chat = real_chat.clone();
            tokio::spawn(async move {
                if let Some(sa) = sticker_audio {
                    if let Err(e) = download_sticker_audio(&client2, &sa, &msg_id).await {
                        tracing::debug!("download de áudio do sticker falhou para {msg_id}: {e}");
                    }
                }
                match download_message_media(&client2, &info, &msg_id).await {
                    Ok(path) => {
                        let _ = client2.store().message_set_media_path(&msg_id, &path);
                        client2.emit(Event::MediaReady {
                            chat,
                            id: msg_id,
                            path,
                        });
                    }
                    Err(e) => tracing::warn!("download de mídia falhou para {msg_id}: {e}"),
                }
            });
        }
    }
    let _ = client
        .store()
        .upsert_chat(&real_chat, None, meta.timestamp as i64);
    if !meta.from_me {
        let _ = client.store().chat_inc_unread(&real_chat);
    }

    // conversa recém-aberta com pouco histórico local: pede ao telefone
    // as mensagens anteriores — uma vez por conversa, em background
    crate::history::maybe_request_backfill(client, &real_chat);

    client.emit(Event::Message(Box::new(IncomingMessage {
        chat: real_chat.clone(),
        sender: meta.sender.to_string(),
        id: meta.id.clone(),
        timestamp: meta.timestamp,
        from_me: meta.from_me,
        text,
        raw: msg,
        content_type,
    })));
    Ok(())
}

/// Desembrulha camadas de empacotamento: ephemeral, view once v1/v2,
/// document-with-caption. O conteúdo real está sempre no fundo.
pub(crate) fn unwrap_message(msg: &wa::Message) -> &wa::Message {
    let mut current = msg;
    loop {
        if let Some(inner) = &current.ephemeral_message {
            if let Some(m) = &inner.message {
                current = m;
                continue;
            }
        }
        if let Some(inner) = &current.view_once_message {
            if let Some(m) = &inner.message {
                current = m;
                continue;
            }
        }
        if let Some(inner) = &current.view_once_message_v2 {
            if let Some(m) = &inner.message {
                current = m;
                continue;
            }
        }
        if let Some(inner) = &current.document_with_caption_message {
            if let Some(m) = &inner.message {
                current = m;
                continue;
            }
        }
        return current;
    }
}

pub(crate) fn extract_text(msg: &wa::Message) -> Option<String> {
    let msg = unwrap_message(msg);
    if let Some(t) = &msg.conversation {
        return Some(t.clone());
    }
    if let Some(etm) = &msg.extended_text_message {
        return etm.text.clone();
    }
    if let Some(m) = [
        msg.image_message.as_ref().and_then(|m| m.caption.as_ref()),
        msg.video_message.as_ref().and_then(|m| m.caption.as_ref()),
        msg.document_message
            .as_ref()
            .and_then(|m| m.caption.as_ref()),
    ]
    .into_iter()
    .flatten()
    .next()
    {
        return Some(m.clone());
    }
    // sem legenda: o nome do arquivo é o melhor texto disponível — bolha
    // vazia parece mensagem quebrada
    if let Some(doc) = &msg.document_message {
        if let Some(name) = &doc.file_name {
            if !name.is_empty() {
                return Some(format!("📄 {name}"));
            }
        }
    }
    if msg.audio_message.is_some() {
        return Some("🎵 áudio".into());
    }
    if let Some(loc) = &msg.location_message {
        let mut out = "📍 ".to_string();
        if let Some(name) = loc.name.as_ref().filter(|n| !n.is_empty()) {
            out.push_str(name);
        } else if let Some(addr) = loc.address.as_ref().filter(|a| !a.is_empty()) {
            out.push_str(addr);
        } else {
            out.push_str("localização");
        }
        if let (Some(lat), Some(lon)) = (loc.degrees_latitude, loc.degrees_longitude) {
            let _ = write!(out, "\nhttps://maps.google.com/?q={lat},{lon}");
        }
        return Some(out);
    }
    if let Some(contact) = &msg.contact_message {
        let name = contact
            .display_name
            .clone()
            .unwrap_or_else(|| "contato".into());
        let phone = contact
            .vcard
            .as_deref()
            .and_then(extract_vcard_phone)
            .unwrap_or_default();
        return Some(format!("CONTACT\n{name}\n{phone}"));
    }
    if let Some(arr) = &msg.contacts_array_message {
        if let Some(first) = arr.contacts.first() {
            let name = first
                .display_name
                .clone()
                .or_else(|| arr.display_name.clone())
                .unwrap_or_else(|| "contato".into());
            let phone = first
                .vcard
                .as_deref()
                .and_then(extract_vcard_phone)
                .unwrap_or_default();
            return Some(format!("CONTACT\n{name}\n{phone}"));
        }
    }
    // enquetes: pergunta + opções em texto — votos não são editáveis,
    // mas a bolha nunca fica vazia
    let poll = msg
        .poll_creation_message
        .as_ref()
        .or(msg.poll_creation_message_v2.as_ref())
        .or(msg.poll_creation_message_v3.as_ref())
        .or(msg.poll_creation_message_v5.as_ref());
    if let Some(poll) = poll {
        let mut out = format!("📊 {}", poll.name.clone().unwrap_or_default());
        for opt in &poll.options {
            if let Some(name) = &opt.option_name {
                let _ = write!(out, "\n▫️ {name}");
            }
        }
        return Some(out);
    }
    if let Some(dsm) = &msg.device_sent_message {
        if let Some(inner) = &dsm.message {
            return extract_text(inner);
        }
    }
    None
}

/// Extrai referência de mensagem citada — `context_info` mora nos subtipos
/// (`extended_text`, image, video, document...). Retorna (`stanza_id`, prévia).
pub(crate) fn extract_quote(msg: &wa::Message) -> (Option<String>, Option<String>) {
    let msg = unwrap_message(msg);
    let ci = msg
        .extended_text_message
        .as_ref()
        .and_then(|m| m.context_info.as_ref())
        .or_else(|| {
            msg.image_message
                .as_ref()
                .and_then(|m| m.context_info.as_ref())
        })
        .or_else(|| {
            msg.video_message
                .as_ref()
                .and_then(|m| m.context_info.as_ref())
        })
        .or_else(|| {
            msg.document_message
                .as_ref()
                .and_then(|m| m.context_info.as_ref())
        })
        .or_else(|| {
            msg.audio_message
                .as_ref()
                .and_then(|m| m.context_info.as_ref())
        })
        .or_else(|| {
            msg.sticker_message
                .as_ref()
                .and_then(|m| m.context_info.as_ref())
        });
    let Some(ci) = ci else { return (None, None) };
    let id = ci.stanza_id.clone();
    let body = ci
        .quoted_message
        .as_ref()
        .and_then(|q| extract_text(q))
        .map(|t| t.chars().take(80).collect::<String>());
    (id, body)
}

pub(crate) fn detect_content_type(msg: &wa::Message) -> String {
    let msg = unwrap_message(msg);
    let msg = msg
        .device_sent_message
        .as_ref()
        .and_then(|dsm| dsm.message.as_deref())
        .unwrap_or(msg);
    let kind = if msg.conversation.is_some() || msg.extended_text_message.is_some() {
        "text"
    } else if msg.image_message.is_some() {
        "image"
    } else if msg.video_message.is_some() {
        "video"
    } else if msg.audio_message.is_some() {
        "audio"
    } else if msg.document_message.is_some() {
        "document"
    } else if msg.sticker_message.is_some() {
        "sticker"
    } else if msg.poll_creation_message.is_some()
        || msg.poll_creation_message_v2.is_some()
        || msg.poll_creation_message_v3.is_some()
        || msg.poll_creation_message_v5.is_some()
    {
        "poll"
    } else if msg.reaction_message.is_some() {
        "reaction"
    } else if msg.location_message.is_some() {
        "location"
    } else if msg.contact_message.is_some() || msg.contacts_array_message.is_some() {
        "contact"
    } else {
        "other"
    };
    kind.into()
}

fn handle_protocol_message(
    client: &Client,
    meta: &MessageMeta,
    protocol: &wa::message::ProtocolMessage,
    real_chat: &str,
) {
    use rz_proto::whatsapp::message::protocol_message::Type as PType;
    let ptype = protocol.r#type.unwrap_or(-1);
    // revogação: "apagar para todos"
    if ptype == PType::Revoke as i32 {
        if let Some(key) = &protocol.key {
            if let Some(target_id) = &key.id {
                let _ = client.store().message_delete(target_id);
                client.emit(Event::MessageRevoked {
                    chat: real_chat.to_string(),
                    msg_id: target_id.clone(),
                });
            }
        }
    }
    // edição de mensagem
    if ptype == PType::MessageEdit as i32 {
        if let (Some(key), Some(edited)) = (&protocol.key, &protocol.edited_message) {
            if let Some(target_id) = &key.id {
                let new_text = extract_text(edited);
                if let Some(body) = &new_text {
                    let _ = client.store().message_edit_body(target_id, body);
                    client.emit(Event::MessageEdited {
                        chat: real_chat.to_string(),
                        msg_id: target_id.clone(),
                        new_body: body.clone(),
                    });
                }
            }
        }
    }
    if let Some(notif) = &protocol.history_sync_notification {
        tracing::info!("history sync notification recebida");
        let client_sync = client.clone();
        let notif = notif.clone();
        tokio::spawn(async move {
            if let Err(e) =
                crate::history::handle_history_sync_notification(&client_sync, &notif).await
            {
                tracing::warn!("falha no history sync: {e}");
            }
        });
        // confirma o recebimento para o telefone continuar mandando chunks
        let id = meta.id.clone();
        let client2 = client.clone();
        tokio::spawn(async move {
            let _ = crate::history::send_protocol_receipt(&client2, &id, "hist_sync").await;
        });
    }
    if let Some(share) = &protocol.app_state_sync_key_share {
        // chaves de appstate: necessárias para sync de contatos/grupos/mute.
        // o appstate em si ainda não está implementado, mas perder as chaves
        // significaria nunca conseguir decifrar o estado — guardamos sempre.
        tracing::info!("appstate key share: {} chaves", share.keys.len());
        for key in &share.keys {
            if let (Some(key_id), Some(data)) = (&key.key_id, &key.key_data) {
                if let Some(id_bytes) = &key_id.key_id {
                    // os bytes crus da chave, não o protobuf — o HKDF da
                    // expansão opera diretamente sobre eles
                    if let (false, Some(raw)) = (id_bytes.is_empty(), &data.key_data) {
                        let _ = client.store().save_appstate_key(id_bytes, raw);
                    }
                }
            }
        }
        // chaves novas destravam o appstate sync — tenta de novo
        let client3 = client.clone();
        tokio::spawn(async move {
            crate::appstate::initial_sync(&client3).await;
        });
    }
    // o servidor avisa que nosso estado está corrompido — resync do zero
    if protocol.app_state_fatal_exception_notification.is_some() {
        tracing::warn!("appstate fatal exception — resync completo");
        for name in ["critical_unblock_low", "regular_high", "regular"] {
            let _ = client
                .store()
                .kv_set(&format!("appstate_version:{name}"), b"0");
        }
        let client4 = client.clone();
        tokio::spawn(async move {
            crate::appstate::initial_sync(&client4).await;
        });
    }
}

/// Identidade sob a qual as sessões de criptografia do remetente são
/// guardadas: prefere o LID quando o par é conhecido — o mesmo valor tem
/// que ser usado no armazenamento de SKDM e na descriptografia, ou as
/// chaves de grupo nunca se encontram.
/// Forma canônica da conversa para persistência/UI: preserva a conversa já
/// existente (seja ela PN vinda do `HistorySync` ou LID) para nunca duplicar
/// o mesmo contato em duas entradas separadas na lista.
pub fn canonical_chat_jid(client: &Client, jid: &Jid) -> String {
    let bare = jid.to_non_ad();
    let bare_str = bare.to_string();
    if bare.server == rz_binary::SERVER_USER {
        if let Ok(Some(lid)) = client.store().lid_for_pn(&bare.user) {
            let lid_str = format!("{lid}@lid");
            if client.store().chat_exists(&lid_str).unwrap_or(false) {
                return lid_str;
            }
            if client.store().chat_exists(&bare_str).unwrap_or(false) {
                return bare_str;
            }
            return lid_str;
        }
    } else if bare.server == "lid" && !client.store().chat_exists(&bare_str).unwrap_or(false) {
        if let Ok(Some(pn)) = client.store().pn_for_lid(&bare.user) {
            let pn_str = format!("{pn}@{}", rz_binary::SERVER_USER);
            if client.store().chat_exists(&pn_str).unwrap_or(false) {
                return pn_str;
            }
        }
    }
    bare_str
}

fn encryption_identity(client: &Client, meta: &MessageMeta) -> Jid {
    if let Some(alt) = &meta.sender_alt {
        if alt.is_lid() {
            return alt.clone();
        }
    }
    if meta.sender.is_lid() {
        return meta.sender.clone();
    }
    if meta.sender.server == rz_binary::SERVER_USER {
        if let Ok(Some(lid)) = client.store().lid_for_pn(&meta.sender.user) {
            if let Ok(lid_jid) = format!("{lid}@lid").parse::<Jid>() {
                return lid_jid.with_device(meta.sender.device);
            }
        }
    }
    meta.sender.clone()
}

async fn handle_skdm(
    client: &Client,
    meta: &MessageMeta,
    skdm: &wa::message::SenderKeyDistributionMessage,
) -> Result<()> {
    let group_id = skdm
        .group_id
        .clone()
        .unwrap_or_else(|| meta.chat.to_string());
    let axolotl = skdm
        .axolotl_sender_key_distribution_message
        .as_deref()
        .ok_or_else(|| ClientError::Internal("skdm vazio".into()))?;
    let sender_addr = encryption_identity(client, meta).signal_address();
    let lock = client.session_lock(&format!("skdm:{group_id}:{sender_addr}"));
    let _guard = lock.lock().await;
    let mut record = client
        .store()
        .sender_key(&group_id, &sender_addr)?
        .unwrap_or_default();
    record.process_distribution(axolotl)?;
    client
        .store()
        .save_sender_key(&group_id, &sender_addr, &record)?;
    Ok(())
}

/// Descriptografa mensagem direta (1:1 ou fanout de participantes de grupo).
async fn decrypt_dm(client: &Client, enc: &Node, sender: &Jid, is_prekey: bool) -> Result<Vec<u8>> {
    let ciphertext = enc
        .content_bytes()
        .ok_or_else(|| ClientError::Internal("enc sem conteúdo".into()))?
        .to_vec();
    let address = sender.signal_address();
    let lock = client.session_lock(&address);
    let _guard = lock.lock().await;

    let store = client.store();
    let device = client.device();
    let mut record = store.session(&address)?.unwrap_or_default();

    let plaintext = if is_prekey {
        // descobre qual prekey único usar
        let wrapper = rz_signal::PreKeySignalMessage::decode(&ciphertext)?;
        let one_time = match wrapper.pre_key_id {
            Some(id) => store.prekey(id)?,
            None => None,
        };
        if wrapper.pre_key_id.is_some() && one_time.is_none() {
            return Err(ClientError::Internal(format!(
                "prekey {} não encontrado no armazenamento",
                wrapper.pre_key_id.unwrap_or_default()
            )));
        }
        let mut outcome = rz_signal::SessionState::decrypt_pre_key(
            &mut record,
            &ciphertext,
            &device.identity,
            device.registration_id,
            &device.signed_pre_key,
            one_time.as_ref(),
        );
        // auto-heal (whatsmeow AutoTrustIdentity): identidade armazenada
        // errada — por troca de aparelho do contato ou sessão envenenada —
        // trava a conversa para sempre se não for descartada. limpa e
        // re-tenta uma única vez confiando na identidade do wire.
        if matches!(&outcome, Err(rz_signal::SignalError::IdentityChanged)) {
            tracing::warn!(
                "identidade de {address} não confere — limpando sessão e re-tentando (auto-trust)"
            );
            client.emit(Event::IdentityChanged {
                address: address.clone(),
            });
            let _ = store.delete_session(&address);
            let _ = store.delete_identity(&address);
            record = rz_signal::SessionRecord::default();
            outcome = rz_signal::SessionState::decrypt_pre_key(
                &mut record,
                &ciphertext,
                &device.identity,
                device.registration_id,
                &device.signed_pre_key,
                one_time.as_ref(),
            );
        }
        if let Err(e) = &outcome {
            let hexl = |b: &[u8]| {
                b.iter().fold(String::new(), |mut acc, x| {
                    let _ = write!(acc, "{x:02x}");
                    acc
                })
            };
            let stored = record
                .current
                .as_ref()
                .map_or_else(|| "sem sessão".into(), |c| hexl(&c.remote_identity));
            tracing::warn!(
                "decrypt_pre_key falhou em {address}: {e} | identidade wire={} stored={}",
                hexl(&wrapper.identity),
                stored
            );
        }
        let outcome = outcome?;
        if let Some(consumed) = outcome.consumed_prekey_id {
            store.delete_prekey(consumed)?;
        }
        outcome.plaintext
    } else {
        let session = record
            .current
            .as_mut()
            .ok_or_else(|| ClientError::NoSession(address.clone()))?;
        session.decrypt(&ciphertext)?
    };

    // registra a identidade na primeira vez (TOFU)
    if let Some(current) = &record.current {
        trust_identity(client, &address, &current.remote_identity)?;
    }
    store.save_session(&address, &record)?;
    Ok(plaintext)
}

fn trust_identity(client: &Client, address: &str, key: &[u8; 32]) -> Result<()> {
    match client.store().identity(address)? {
        Some(existing) if &existing != key => {
            return Err(ClientError::IdentityChanged);
        }
        None => client.store().save_identity(address, key)?,
        _ => {}
    }
    Ok(())
}

/// Descriptografa mensagem de grupo com sender key.
async fn decrypt_group(client: &Client, enc: &Node, sender: &Jid, chat: &Jid) -> Result<Vec<u8>> {
    let ciphertext = enc
        .content_bytes()
        .ok_or_else(|| ClientError::Internal("enc sem conteúdo".into()))?
        .to_vec();
    let group = chat.to_string();
    let sender_addr = sender.signal_address();
    let lock = client.session_lock(&format!("sk:{group}:{sender_addr}"));
    let _guard = lock.lock().await;

    let mut record = client
        .store()
        .sender_key(&group, &sender_addr)?
        .ok_or_else(|| ClientError::NoSession(format!("sender key {sender_addr} em {group}")))?;
    let plaintext = record.decrypt(&ciphertext)?;
    client
        .store()
        .save_sender_key(&group, &sender_addr, &record)?;
    Ok(plaintext)
}

// ---------- envio ----------

/// Resolve a lista de dispositivos dos usuários via usync.
pub async fn get_user_devices(client: &Client, jids: &[Jid]) -> Result<Vec<Jid>> {
    // números BR móveis têm forma ambígua com/sem o nono dígito e o
    // servidor não normaliza: contas antigas existem só na forma curta.
    // consultamos as duas formas quando o padrão casa (55 + DDD + 9xxxx).
    let mut expanded: Vec<Jid> = Vec::new();
    for j in jids {
        expanded.push(j.clone());
        if j.server == rz_binary::SERVER_USER && j.user.len() == 13 && j.user.starts_with("55") {
            // 55 DDD 9 XXXXXXXX → tira o primeiro 9 do assinante
            let short = format!("{}{}@s.whatsapp.net", &j.user[..4], &j.user[5..]);
            if let Ok(alt) = short.parse::<Jid>() {
                tracing::debug!("usync: incluindo forma curta BR {short}");
                expanded.push(alt);
            }
        }
    }
    let users: Vec<Node> = expanded
        .iter()
        .map(|j| Node::new("user").attr("jid", NodeValue::Jid(j.to_non_ad())))
        .collect();
    let server = Jid::new("", rz_binary::SERVER_USER);
    let sid = format!("{}-{}", client.next_request_id(), "0");
    let query = Node::new("usync")
        .attr("sid", sid)
        .attr("mode", "query")
        .attr("last", "true")
        .attr("index", "0")
        .attr("context", "message")
        .children(vec![
            Node::new("query").children(vec![
                Node::new("devices").attr("version", "2"),
                Node::new("lid"),
            ]),
            Node::new("list").children(users),
        ]);
    let resp = client.send_iq("usync", "get", &server, vec![query]).await?;
    tracing::debug!("usync resposta completa: {resp:?}");
    let mut devices = Vec::new();
    let usync = resp
        .get_child("usync")
        .cloned()
        .unwrap_or_else(|| Node::new("usync"));
    let list = usync
        .get_child("list")
        .cloned()
        .unwrap_or_else(|| Node::new("list"));
    for user in list.child_nodes() {
        if user.tag != "user" {
            continue;
        }
        let Some(jid_str) = user.attr_string("jid") else {
            continue;
        };
        let Ok(base_jid) = jid_str.parse::<Jid>() else {
            continue;
        };
        // mapeamento PN→LID embutido na resposta — essencial para criptografar
        // para contatos novos no mundo LID-first
        if let Some(lid_node) = user.get_child("lid") {
            if let Some(lid_val) = lid_node.attr_string("val") {
                let lid_user = lid_val.split('@').next().unwrap_or(&lid_val);
                let lid_user = lid_user.split(':').next().unwrap_or(lid_user);
                let _ = client.store().save_lid_mapping(&base_jid.user, lid_user);
            }
        }
        let Some(devices_node) = user.get_child("devices") else {
            continue;
        };
        let Some(device_list) = devices_node.get_child("device-list") else {
            continue;
        };
        for device in device_list.child_nodes() {
            if device.tag != "device" {
                continue;
            }
            if let Some(id) = device.attr_string("id").and_then(|i| i.parse::<u16>().ok()) {
                devices.push(base_jid.with_device(id));
            }
        }
    }
    Ok(devices)
}

/// Cria ou valida sessão com um dispositivo a partir do bundle de prekey.
async fn process_bundle(client: &Client, jid: &Jid, bundle: &PreKeyBundle) -> Result<()> {
    let address = jid.signal_address();
    let lock = client.session_lock(&address);
    let _guard = lock.lock().await;
    let store = client.store();

    // confiança na identidade: se mudou, limpa e confia de novo (auto-trust)
    match store.identity(&address)? {
        Some(existing) if existing != bundle.identity => {
            tracing::warn!("identidade de {jid} mudou — reconfiando");
            client.emit(Event::IdentityChanged {
                address: address.clone(),
            });
            store.delete_identity(&address)?;
            store.delete_session(&address)?;
        }
        _ => {}
    }
    store.save_identity(&address, &bundle.identity)?;

    let mut record = store.session(&address)?.unwrap_or_default();
    let device = client.device();
    let base_key = rz_signal::KeyPair::generate();
    let state = rz_signal::SessionState::initialize_initiator(
        &device.identity,
        device.registration_id,
        bundle.identity,
        bundle.registration_id,
        bundle.signed_pre_key,
        bundle.signed_pre_key_id,
        &bundle.signed_pre_key_signature,
        bundle.pre_key,
        &base_key,
    )?;
    record.install(state);
    store.save_session(&address, &record)?;
    Ok(())
}

/// Criptografa `plaintext` para um dispositivo. Retorna (nó enc, `era_pkmsg`).
async fn encrypt_for_device(
    client: &Client,
    plaintext: &[u8],
    wire_jid: &Jid,
    encryption_jid: &Jid,
    enc_extra: &[(&str, &str)],
) -> Result<(Node, bool)> {
    let address = encryption_jid.signal_address();
    let lock = client.session_lock(&address);
    let _guard = lock.lock().await;
    let store = client.store();
    let mut record = store
        .session(&address)?
        .ok_or_else(|| ClientError::NoSession(address.clone()))?;
    let session = record
        .current
        .as_mut()
        .ok_or_else(|| ClientError::NoSession(address.clone()))?;
    let padded = pad_message(plaintext);
    let (ciphertext, is_prekey) = session.encrypt(&padded)?;
    store.save_session(&address, &record)?;
    let _ = wire_jid; // o embrulho em <to jid=...> é feito pelo chamador
    let mut enc = Node::new("enc")
        .attr("v", "2")
        .attr("type", if is_prekey { "pkmsg" } else { "msg" });
    for (k, v) in enc_extra {
        enc = enc.attr(*k, *v);
    }
    let enc = enc.bytes(ciphertext);
    Ok((enc, is_prekey))
}

/// tctoken armazenado para um contato (emitido pelo servidor quando o
/// contato interage). expira em janelas de 7 dias — 4 buckets (~28 dias).
fn tc_token_for(client: &Client, lid_user: &str) -> Option<Vec<u8>> {
    let token = client
        .store()
        .kv_get(&format!("tctoken:{lid_user}"))
        .ok()??;
    if token.is_empty() {
        return None;
    }
    let ts: i64 = client
        .store()
        .kv_get(&format!("tctoken_ts:{lid_user}"))
        .ok()?
        .and_then(|b| String::from_utf8(b).ok())
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    // expiração por buckets de 7 dias como no whatsmeow
    let now = chrono_now();
    let bucket = 604_800i64;
    let cutoff = (now / bucket - 3) * bucket;
    if ts > 0 && ts < cutoff {
        return None;
    }
    Some(token)
}

/// Resolve o usuário LID de um destinatário DM (PN ou LID).
fn lid_user_for(client: &Client, to: &Jid) -> Option<String> {
    if to.server == "lid" {
        Some(to.user.clone())
    } else if to.server == rz_binary::SERVER_USER {
        client.store().lid_for_pn(&to.user).ok()?
    } else {
        None
    }
}

/// Emite trusted-contact token para um contato (whatsmeow
/// issuePrivacyToken): registra no servidor a interação — parte do fluxo
/// normal de envio DM, rodada uma vez por semana por contato.
pub async fn issue_privacy_token(client: &Client, lid_user: &str) -> Result<()> {
    let now = chrono_now();
    // um por bucket semanal — o servidor ignora repetições dentro do bucket
    let bucket = now / 604_800;
    let key = format!("tctoken_issued:{lid_user}");
    if let Ok(Some(b)) = client.store().kv_get(&key) {
        if String::from_utf8(b)
            .ok()
            .and_then(|s| s.parse::<i64>().ok())
            == Some(bucket)
        {
            return Ok(());
        }
    }
    issue_privacy_token_inner(client, lid_user, now, bucket).await
}

/// Variante sem cache de bucket — diagnóstico manual via socket.
pub async fn issue_privacy_token_forced(client: &Client, lid_user: &str) {
    let now = chrono_now();
    let bucket = now / 604_800;
    if let Err(e) = issue_privacy_token_inner(client, lid_user, now, bucket).await {
        tracing::warn!("tctoken forçado falhou: {e}");
    } else {
        tracing::info!("tctoken emitido para {lid_user}");
    }
}

async fn issue_privacy_token_inner(
    client: &Client,
    lid_user: &str,
    now: i64,
    bucket: i64,
) -> Result<()> {
    let key = format!("tctoken_issued:{lid_user}");
    let jid: Jid = format!("{lid_user}@lid")
        .parse()
        .map_err(|_| ClientError::Internal("lid inválido".into()))?;
    let server = Jid::new("", rz_binary::SERVER_USER);
    let token = Node::new("token")
        .attr("jid", NodeValue::Jid(jid))
        .attr("t", now.to_string())
        .attr("type", "trusted_contact");
    let tokens = Node::new("tokens").children(vec![token]);
    match client
        .send_iq("privacy", "set", &server, vec![tokens])
        .await
    {
        Ok(resp) => {
            // a resposta carrega os tokens emitidos — é a via que não
            // depende de esperar push do servidor (whatsmeow/whatsapp-rust
            // parseiam o mesmo formato)
            if let Some(tokens_node) = resp.get_child("tokens") {
                for token_node in tokens_node.child_nodes() {
                    if token_node.tag != "token" {
                        continue;
                    }
                    let Some(jid_s) = token_node.attr_string("jid") else {
                        continue;
                    };
                    let user = jid_s.split('@').next().unwrap_or(&jid_s).to_string();
                    let ts: i64 = token_node
                        .attr_string("t")
                        .and_then(|t| t.parse().ok())
                        .unwrap_or(0);
                    if let Some(bytes) = token_node.content_bytes() {
                        tracing::info!(
                            "tctoken de {user} na resposta da emissão ({} bytes)",
                            bytes.len()
                        );
                        let _ = client.store().kv_set(&format!("tctoken:{user}"), bytes);
                        let _ = client
                            .store()
                            .kv_set(&format!("tctoken_ts:{user}"), ts.to_string().as_bytes());
                    }
                }
            }
            tracing::debug!(
                "tctoken emitido para {lid_user}: {:?}",
                resp.attr_string("type")
            );
            let _ = client.store().kv_set(&key, bucket.to_string().as_bytes());
        }
        Err(e) => {
            tracing::debug!("emissão de tctoken para {lid_user} falhou: {e}");
        }
    }
    Ok(())
}

/// cstoken anti-spam (whatsmeow generateCsToken): `HMAC-SHA256`(`nct_salt`,
/// lid do destinatário). O servidor exige essa prova em DMs — sem ela a
/// mensagem é aceita no ack mas descartada sem nunca chegar aos devices.
fn cs_token_for(client: &Client, to: &Jid) -> Option<Vec<u8>> {
    if to.server != "lid" && to.server != rz_binary::SERVER_USER {
        return None;
    }
    let lid_user = if to.server == "lid" {
        to.user.clone()
    } else {
        client.store().lid_for_pn(&to.user).ok()??
    };
    let salt = client.store().kv_get("nct_salt").ok()??;
    if salt.is_empty() {
        return None;
    }
    let lid_str = format!("{lid_user}@lid");
    Some(rz_signal::crypto::hmac_sha256(&salt, &[lid_str.as_bytes()]).to_vec())
}

/// Nó `<device-identity>` com os bytes da conta assinada — whatsmeow
/// inclui em toda mensagem que carrega pkmsg: é como o destinatário
/// verifica que a identidade nova realmente pertence à nossa conta.
fn device_identity_node(client: &Client) -> Option<Node> {
    let bytes = client.device().account.unwrap_or_default();
    if bytes.is_empty() {
        None
    } else {
        Some(Node::new("device-identity").bytes(bytes))
    }
}

/// Envia uma mensagem de texto (ou qualquer `wa::Message`) para um chat 1:1.
pub async fn send_message(client: &Client, to: &Jid, message: &wa::Message) -> Result<String> {
    send_message_attrs(client, to, message, &[]).await
}

/// Versão interna com atributos extras no nó — edit/revoke precisam do
/// atributo edit ("1" edição, "7" revoke próprio, "8" revoke de admin).
async fn send_message_attrs(
    client: &Client,
    to: &Jid,
    message: &wa::Message,
    extra_attrs: &[(&str, &str)],
) -> Result<String> {
    let own = client.device();
    let own_jid_str = own.jid.clone().ok_or(ClientError::NotPaired)?;
    let own_jid: Jid = own_jid_str
        .parse()
        .map_err(|_| ClientError::Internal("jid próprio inválido".into()))?;
    let own_lid_jid: Option<Jid> = own.lid.as_deref().and_then(|l| l.parse().ok());

    if to.is_group() {
        return send_group_message(client, to, message, &own_jid, own_lid_jid.as_ref()).await;
    }

    let id = generate_message_id(client);
    let plaintext = message.encode_to_vec();

    // dispositivos: destinatário + todos os nossos. contas modernas são
    // LID-first: os nossos devices são consultados pelo LID (whatsmeow
    // ownID=getOwnLID para destinatários LID) — pela forma PN o servidor
    // pode indexar diferente e as cópias DSM nunca saem
    let own_query = own_lid_jid.clone().unwrap_or_else(|| own_jid.clone());
    let targets = vec![to.to_non_ad(), own_query.to_non_ad()];
    tracing::debug!("send: consultando dispositivos de {to}");
    let mut devices = get_user_devices(client, &targets).await?;
    devices.sort();
    devices.dedup();
    tracing::debug!("send: {} dispositivos: {:?}", devices.len(), devices);
    // retarget para a forma canônica quando o número veio na forma ambígua
    // BR: se nenhum device pertence ao user digitado mas algum pertence à
    // forma curta, o `to` da mensagem tem que ser ela — criptografia para
    // devices certos com destinatário errado não entrega nada
    let canonical_to;
    let to = if !devices
        .iter()
        .any(|d| d.user == to.user && d.server == to.server)
        && to.server == rz_binary::SERVER_USER
        && to.user.len() == 13
        && to.user.starts_with("55")
    {
        let short = format!("{}{}", &to.user[..4], &to.user[5..]);
        if devices.iter().any(|d| d.user == short) {
            canonical_to = format!("{short}@s.whatsapp.net")
                .parse()
                .unwrap_or_else(|_| to.clone());
            tracing::info!("send: retarget {to} → {canonical_to} (forma BR curta)");
            &canonical_to
        } else {
            to
        }
    } else {
        to
    };

    // whatsmeow send.go:341-365: contas modernas (LID-first) exigem que DM
    // para destinatário PN com LID conhecido seja endereçada ao LID com
    // `peer_recipient_pn` — misturar `to` em PN com `own_lid` em `<participants>`
    // faz o servidor rejeitar a stanza
    let original_pn_to: Option<Jid> = (to.server == rz_binary::SERVER_USER).then(|| to.to_non_ad());
    let lid_target_storage: Option<Jid> = if to.server == rz_binary::SERVER_USER {
        client
            .store()
            .lid_for_pn(&to.user)
            .ok()
            .flatten()
            .and_then(|lid| format!("{lid}@lid").parse::<Jid>().ok())
    } else {
        None
    };
    let wire_to = lid_target_storage.as_ref().map_or(to, |lid_to| {
        // alinha os devices do destinatário no fanout para @lid (igual to)
        for d in &mut devices {
            if d.server == rz_binary::SERVER_USER && d.user == to.user {
                *d = lid_to.with_device(d.device);
            }
        }
        devices.sort();
        devices.dedup();
        tracing::debug!("send: endereçando DM via LID {to} → {lid_to}");
        lid_to
    });

    // para os próprios outros dispositivos: DeviceSentMessage embrulhado
    let dsm = wa::Message {
        device_sent_message: Some(Box::new(wa::message::DeviceSentMessage {
            destination_jid: Some(wire_to.to_string()),
            message: Some(Box::new(message.clone())),
            phash: None,
        })),
        message_context_info: message.message_context_info.clone(),
        ..Default::default()
    };
    let dsm_plaintext = dsm.encode_to_vec();

    let enc_extra: &[(&str, &str)] = match media_type_of(message) {
        Some(mt) => &[("mediatype", mt)],
        None => &[],
    };
    let (participant_nodes, any_pkmsg) = encrypt_fanout(
        client,
        &devices,
        &plaintext,
        Some(&dsm_plaintext),
        &own_jid,
        own_lid_jid.as_ref(),
        enc_extra,
    )
    .await?;

    let msg_type = detect_content_type(message);
    let mut node = Node::new("message")
        .attr("id", id.clone())
        .attr("type", if msg_type == "text" { "text" } else { "media" })
        .attr("to", NodeValue::Jid(wire_to.clone()));
    // whatsmeow: mensagem para LID carrega o PN do destinatário — sem ele
    // o servidor pode rotear como conta inexistente e nada chega
    if wire_to.server == "lid" {
        let peer_pn = original_pn_to.or_else(|| {
            client
                .store()
                .pn_for_lid(&wire_to.user)
                .ok()
                .flatten()
                .and_then(|pn| format!("{pn}@s.whatsapp.net").parse::<Jid>().ok())
        });
        if let Some(pn_jid) = peer_pn {
            node = node.attr("peer_recipient_pn", NodeValue::Jid(pn_jid));
        }
    }
    for (k, v) in extra_attrs {
        node = node.attr(*k, *v);
    }
    let mut children = vec![Node::new("participants").children(participant_nodes)];
    // pkmsg estabelece sessão nova: o destinatário só confia com a
    // identidade assinada da conta junto — whatsmeow makeDeviceIdentityNode.
    // sem ela o servidor dá ack e descarta a stanza inteira, para todos os
    // devices, sem erro nem retry
    if any_pkmsg {
        if let Some(di) = device_identity_node(client) {
            children.push(di);
        }
    }
    // prova anti-spam: tctoken (trusted contact, emitido pelo servidor)
    // tem precedência; cstoken (derivado do salt NCT) é o fallback —
    // whatsmeow choose_privacy_token
    let lid_user = lid_user_for(client, to);
    let tct = lid_user.as_deref().and_then(|u| tc_token_for(client, u));
    if let Some(tct) = tct {
        children.push(Node::new("tctoken").bytes(tct));
    } else if let Some(cst) = cs_token_for(client, to) {
        children.push(Node::new("cstoken").bytes(cst));
    }
    node = node.children(children);
    tracing::debug!(
        "send: stanza attrs={:?} filhos={:?}",
        node.attrs,
        node.child_nodes()
            .iter()
            .map(|c| {
                let inner: Vec<String> = c
                    .child_nodes()
                    .iter()
                    .map(|t| {
                        format!(
                            "{}:{}",
                            t.attr_string("jid").unwrap_or_default(),
                            t.get_child("enc")
                                .and_then(|e| e.attr_string("type"))
                                .unwrap_or_default()
                        )
                    })
                    .collect();
                format!(
                    "{}({} bytes){inner:?}",
                    c.tag,
                    c.content_bytes().map_or(0, <[u8]>::len)
                )
            })
            .collect::<Vec<_>>()
    );

    // persistência otimista: a mensagem aparece na hora como pendente em
    // vez de esperar a volta da rede — o ack depois só avança o status.
    // reações e mensagens de protocolo (edição/revogação) não são bolhas:
    // a cópia DSM que volta já atualiza a mensagem-alvo diretamente.
    // edições vão embrulhadas em edited_message no nível superior (o
    // protocol_message fica dentro do wrapper), então o wrapper também
    // precisa contar como anotação
    let is_annotation = message.reaction_message.is_some()
        || message.protocol_message.is_some()
        || message.edited_message.is_some();
    let now = chrono_now();
    let chat_key = canonical_chat_jid(client, to);
    if is_annotation {
        // mesmo sem bolha, o raw é necessário para reenvio pós-retry —
        // guarda silenciosamente com tipo invisível à UI
        let raw = rz_store::StoredMessage {
            chat_jid: chat_key.clone(),
            msg_id: id.clone(),
            sender: own_jid_str.clone(),
            ts: now,
            from_me: true,
            kind: "hidden".into(),
            body: None,
            raw: Some(message.encode_to_vec()),
            media_path: None,
            status: "pending".into(),
            quoted_id: None,
            quoted_body: None,
            reactions: None,
        };
        let _ = client.store().insert_message(&raw);
    } else {
        let (quoted_id, quoted_body) = extract_quote(message);
        let optimistic = rz_store::StoredMessage {
            chat_jid: chat_key.clone(),
            msg_id: id.clone(),
            sender: own_jid_str.clone(),
            ts: now,
            from_me: true,
            kind: detect_content_type(message),
            body: extract_text(message),
            raw: Some(message.encode_to_vec()),
            media_path: None,
            status: "pending".into(),
            quoted_id,
            quoted_body,
            reactions: None,
        };
        let _ = client.store().insert_message(&optimistic);
        let _ = client.store().upsert_chat(&chat_key, None, now);
        client.emit(Event::Message(Box::new(IncomingMessage {
            chat: chat_key.clone(),
            sender: own_jid_str.clone(),
            id: id.clone(),
            timestamp: now as u64,
            from_me: true,
            text: extract_text(message),
            raw: message.clone(),
            content_type: detect_content_type(message),
        })));
    }

    // o servidor confirma com <ack id=…> — registra waiter antes de enviar
    let (tx, rx) = tokio::sync::oneshot::channel();
    client
        .shared()
        .waiters
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(id.clone(), tx);
    if let Err(e) = client.send_node(&node).await {
        client
            .shared()
            .waiters
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&id);
        let _ = client.store().message_set_status(&id, "failed");
        return Err(e);
    }
    tracing::debug!("send: mensagem {id} no fio, aguardando ack");
    match tokio::time::timeout(std::time::Duration::from_secs(12), rx).await {
        Ok(Ok(ack)) => {
            if let Some(err) = ack.attr_string("error") {
                tracing::warn!(id = %id, to = %wire_to, error = %err, "send: servidor rejeitou DM");
                let _ = client.store().message_set_status(&id, "failed");
                return Err(ClientError::Internal(format!("servidor rejeitou: {err}")));
            }
            let ts = ack
                .attr_string("t")
                .and_then(|t| t.parse::<i64>().ok())
                .unwrap_or_else(chrono_now);
            let _ = client.store().message_set_status(&id, "server_ack");
            // fluxo whatsmeow: após DM enviada, registra a interação no
            // servidor emitindo o trusted-contact token (uma vez/semana)
            if let Some(lu) = lid_user_for(client, to) {
                let client2 = client.clone();
                tokio::spawn(async move {
                    let _ = issue_privacy_token(&client2, &lu).await;
                });
            }
            let _ = client
                .store()
                .upsert_chat(&canonical_chat_jid(client, to), None, ts);
            Ok(id)
        }
        Ok(Err(_)) => {
            let _ = client.store().message_set_status(&id, "failed");
            Err(ClientError::SocketClosed)
        }
        Err(_) => {
            // timeout não significa fracasso: a mensagem pode ter sido
            // entregue e o ack perdido — mas tratamos como incerteza
            Err(ClientError::Timeout)
        }
    }
}

/// Criptografa para todos os dispositivos, buscando bundles onde falta sessão.
/// Tipo de mídia para o atributo mediatype dos enc — sem ele o receptor
/// não sabe renderizar a mensagem inline (whatsmeow getMediaTypeFromMessage).
pub(crate) fn media_type_of(msg: &wa::Message) -> Option<&'static str> {
    let msg = unwrap_message(msg);
    if let Some(etm) = &msg.extended_text_message {
        if etm.title.is_some() {
            return Some("url");
        }
    }
    if msg.image_message.is_some() {
        return Some("image");
    }
    if msg.sticker_message.is_some() {
        return Some("sticker");
    }
    if msg.document_message.is_some() {
        return Some("document");
    }
    if let Some(audio) = &msg.audio_message {
        return Some(if audio.ptt.unwrap_or(false) {
            "ptt"
        } else {
            "audio"
        });
    }
    if let Some(video) = &msg.video_message {
        return Some(if video.gif_playback.unwrap_or(false) {
            "gif"
        } else {
            "video"
        });
    }
    if msg.contact_message.is_some() {
        return Some("vcard");
    }
    None
}

async fn encrypt_fanout(
    client: &Client,
    devices: &[Jid],
    plaintext: &[u8],
    dsm_plaintext: Option<&[u8]>,
    own_jid: &Jid,
    own_lid: Option<&Jid>,
    enc_extra: &[(&str, &str)],
) -> Result<(Vec<Node>, bool)> {
    // resolve identidades de criptografia: PN vira LID quando mapeado
    let mut encryption: Vec<(Jid, Jid)> = Vec::new();
    for device in devices {
        let is_own_user =
            device.user == own_jid.user || own_lid.is_some_and(|l| l.user == device.user);
        if is_own_user && device.device == own_jid.device {
            continue; // não criptografa para o próprio dispositivo
        }
        let mut enc_jid = device.clone();
        if device.server == rz_binary::SERVER_USER {
            if let Ok(Some(lid)) = client.store().lid_for_pn(&device.user) {
                if let Ok(mut lid_jid) = format!("{lid}@lid").parse::<Jid>() {
                    lid_jid.device = device.device;
                    enc_jid = lid_jid;
                }
            }
        }
        encryption.push((device.clone(), enc_jid));
    }

    // sessões ausentes → buscar bundles
    let mut missing = Vec::new();
    for (_, enc_jid) in &encryption {
        let addr = enc_jid.signal_address();
        if client
            .store()
            .session(&addr)?
            .is_none_or(|r| r.current.is_none())
        {
            missing.push(enc_jid.clone());
        }
    }
    if !missing.is_empty() {
        let bundles = fetch_prekeys(client, &missing).await?;
        for (jid, bundle) in &bundles {
            if let Err(e) = process_bundle(client, jid, bundle).await {
                tracing::warn!("falha ao processar bundle de {jid}: {e}");
            }
        }
    }

    let own_user_variants: Vec<&str> = {
        let mut v = vec![own_jid.user.as_str()];
        if let Some(lid) = own_lid {
            v.push(lid.user.as_str());
        }
        v
    };

    let mut nodes = Vec::new();
    let mut any_pkmsg = false;
    for (wire_jid, enc_jid) in &encryption {
        let is_own_device = own_user_variants.contains(&wire_jid.user.as_str());
        let content = if is_own_device {
            dsm_plaintext.unwrap_or(plaintext)
        } else {
            plaintext
        };
        match encrypt_for_device(client, content, wire_jid, enc_jid, enc_extra).await {
            Ok((enc, is_pk)) => {
                any_pkmsg = any_pkmsg || is_pk;
                nodes.push(
                    Node::new("to")
                        .attr("jid", NodeValue::Jid(wire_jid.clone()))
                        .children(vec![enc]),
                );
            }
            Err(e) => {
                tracing::warn!("falha ao criptografar para {wire_jid}: {e}");
            }
        }
    }
    if nodes.is_empty() {
        return Err(ClientError::Internal(
            "nenhum dispositivo criptografado".into(),
        ));
    }
    Ok((nodes, any_pkmsg))
}

/// Envia mensagem para grupo: sender key única + SKDM por dispositivo.
async fn send_group_message(
    client: &Client,
    to: &Jid,
    message: &wa::Message,
    own_jid: &Jid,
    own_lid: Option<&Jid>,
) -> Result<String> {
    let id = generate_message_id(client);
    send_group_message_inner(client, to, message, own_jid, own_lid, &id, true).await
}

/// Core do envio de grupo, parametrizado para reuso no reenvio pós-retry:
/// o id precisa ser o original e a persistência/evento já aconteceram.
async fn send_group_message_inner(
    client: &Client,
    to: &Jid,
    message: &wa::Message,
    own_jid: &Jid,
    own_lid: Option<&Jid>,
    id: &str,
    persist: bool,
) -> Result<String> {
    let id = id.to_string();
    let plaintext = message.encode_to_vec();
    let group_id = to.to_string();

    // nossa identidade de remetente no grupo é o LID
    let sender_lid = own_lid.map_or_else(|| own_jid.clone(), Jid::clone);
    // o nome da sender key carrega o device real — whatsmeow usa
    // getOwnLID().SignalAddress() com device, e os receptores derivam o
    // nome do from da mensagem (que o servidor carimba com nosso device)
    let sender_addr = sender_lid.signal_address();

    // garante sender key e produz distribuição
    let lock = client.session_lock(&format!("skself:{group_id}"));
    let distribution_bytes;
    let ciphertext;
    {
        let _guard = lock.lock().await;
        let mut record = client
            .store()
            .sender_key(&group_id, &sender_addr)?
            .unwrap_or_default();
        distribution_bytes = record.create_distribution();
        let padded = pad_message(&plaintext);
        ciphertext = record.encrypt(&padded)?;
        client
            .store()
            .save_sender_key(&group_id, &sender_addr, &record)?;
    }

    // participantes do grupo: consulta metadados
    let participants = get_group_participants(client, to).await?;

    // SKDM embrulhado numa wa::Message
    let skdm = wa::Message {
        sender_key_distribution_message: Some(wa::message::SenderKeyDistributionMessage {
            group_id: Some(group_id.clone()),
            axolotl_sender_key_distribution_message: Some(distribution_bytes),
        }),
        ..Default::default()
    };
    let skdm_plaintext = skdm.encode_to_vec();

    // devices de todos os participantes
    let participant_jids: Vec<Jid> = participants.iter().map(rz_binary::Jid::to_non_ad).collect();
    let mut devices = get_user_devices(client, &participant_jids).await?;
    devices.sort();
    devices.dedup();

    let (participant_nodes, any_pkmsg) = encrypt_fanout(
        client,
        &devices,
        &skdm_plaintext,
        None,
        own_jid,
        own_lid,
        &[],
    )
    .await?;

    let mut skmsg = Node::new("enc").attr("v", "2").attr("type", "skmsg");
    if let Some(mt) = media_type_of(message) {
        skmsg = skmsg.attr("mediatype", mt);
    }
    let skmsg = skmsg.bytes(ciphertext);
    let msg_type = detect_content_type(message);
    let node = Node::new("message")
        .attr("id", id.clone())
        .attr("type", if msg_type == "text" { "text" } else { "media" })
        .attr("to", NodeValue::Jid(to.clone()))
        .attr("phash", participant_list_hash_v2(&devices))
        .children({
            let mut c = vec![Node::new("participants").children(participant_nodes), skmsg];
            if any_pkmsg {
                if let Some(di) = device_identity_node(client) {
                    c.push(di);
                }
            }
            c
        });
    // persistência otimista — mesmo critério das DMs: aparece na hora
    // como pendente e o ack do servidor avança o status
    if persist {
        let now = chrono_now();
        let (quoted_id, quoted_body) = extract_quote(message);
        let optimistic = rz_store::StoredMessage {
            chat_jid: group_id.clone(),
            msg_id: id.clone(),
            sender: own_jid.to_string(),
            ts: now,
            from_me: true,
            kind: detect_content_type(message),
            body: extract_text(message),
            raw: Some(message.encode_to_vec()),
            media_path: None,
            status: "pending".into(),
            quoted_id,
            quoted_body,
            reactions: None,
        };
        let _ = client.store().insert_message(&optimistic);
        let _ = client.store().upsert_chat(&group_id, None, now);
        client.emit(Event::Message(Box::new(IncomingMessage {
            chat: group_id.clone(),
            sender: own_jid.to_string(),
            id: id.clone(),
            timestamp: now as u64,
            from_me: true,
            text: extract_text(message),
            raw: message.clone(),
            content_type: detect_content_type(message),
        })));
    }
    // mesmo padrão das DMs: waiter registrado antes de enviar, ack avança
    // o status para server_ack
    let (tx, rx) = tokio::sync::oneshot::channel();
    client
        .shared()
        .waiters
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(id.clone(), tx);
    if let Err(e) = client.send_node(&node).await {
        client
            .shared()
            .waiters
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&id);
        let _ = client.store().message_set_status(&id, "failed");
        return Err(e);
    }
    if let Ok(Ok(ack)) = tokio::time::timeout(std::time::Duration::from_secs(12), rx).await {
        if let Some(err) = ack.attr_string("error") {
            let _ = client.store().message_set_status(&id, "failed");
            return Err(ClientError::Internal(format!("servidor rejeitou: {err}")));
        }
        let _ = client.store().message_set_status(&id, "server_ack");
        Ok(id)
    } else {
        let _ = client.store().message_set_status(&id, "failed");
        Err(ClientError::Internal(
            "timeout aguardando ack de grupo".into(),
        ))
    }
}

/// Consulta os participantes de um grupo. O IQ vai para o próprio JID do
/// grupo com `<query request="interactive"/>` — como o whatsmeow. Também
/// aproveita os pares PN/LID que o servidor devolve em cada participante.
pub async fn get_group_participants(client: &Client, group: &Jid) -> Result<Vec<Jid>> {
    fn scan(node: &Node, out: &mut Vec<Jid>, client: &Client) {
        for child in node.child_nodes() {
            if child.tag == "participant" {
                if let Some(j) = child.attr_jid("jid") {
                    out.push(j);
                }
                // mapeamento PN↔LID embutido em cada participante
                let pn = child.attr_jid("phone_number");
                let lid = child.attr_jid("lid");
                if let (Some(pn), Some(lid)) = (pn, lid) {
                    let _ = client.store().save_lid_mapping(&pn.user, &lid.user);
                }
            } else {
                scan(child, out, client);
            }
        }
    }
    let resp = client
        .send_iq(
            "w:g2",
            "get",
            group,
            vec![Node::new("query").attr("request", "interactive")],
        )
        .await?;

    let mut out = Vec::new();
    scan(&resp, &mut out, client);
    Ok(out)
}

/// Hash de participantes v2: sha256 dos JIDs de dispositivo (formato
/// completo user:agent.device@server) ordenados e concatenados, primeiros
/// 6 bytes em base64 — exigido pelo servidor em fanouts de grupo.
fn participant_list_hash_v2(devices: &[Jid]) -> String {
    use base64::Engine as _;
    let mut strs: Vec<String> = devices
        .iter()
        .map(|j| {
            // ADString do whatsmeow: sempre user.agent:device@server
            format!("{}.{}:{}@{}", j.user, j.agent, j.device, j.server)
        })
        .collect();
    strs.sort();
    let digest = sha2::Sha256::digest(strs.concat().as_bytes());
    format!(
        "2:{}",
        base64::engine::general_purpose::STANDARD_NO_PAD.encode(&digest[..6])
    )
}

fn chrono_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

/// Gera ID de mensagem no formato do `WhatsApp` Web: hex uppercase aleatório.
pub fn generate_message_id(client: &Client) -> String {
    // formato web (whatsmeow GenerateMessageID): "3EB0" + 9 bytes do sha256
    // de (timestamp-be + user@c.us + 16 random) em hex maiúsculo — o
    // servidor espera esse envelope de clientes web e descarta ids fora
    // de formato sem erro
    let now = chrono_now();
    let mut data = Vec::with_capacity(8 + 32 + 16);
    data.extend_from_slice(&now.to_be_bytes());
    if let Some(jid) = client.device().jid {
        let user = jid.split('@').next().unwrap_or(&jid);
        data.extend_from_slice(user.as_bytes());
        data.extend_from_slice(b"@c.us");
    }
    let mut rand = [0u8; 16];
    #[allow(clippy::expect_used)]
    getrandom::fill(&mut rand).expect("rng");
    data.extend_from_slice(&rand);
    let hash = sha2::Sha256::digest(&data);
    let hex = hash[..9].iter().fold(String::new(), |mut acc, b| {
        let _ = write!(acc, "{b:02X}");
        acc
    });
    format!("3EB0{hex}")
}

/// Envia um texto simples — atalho de conveniência.
pub async fn send_text(client: &Client, to: &Jid, text: &str) -> Result<String> {
    let message = wa::Message {
        conversation: Some(text.to_string()),
        ..Default::default()
    };
    send_message(client, to, &message).await
}

/// Envia texto como resposta a outra mensagem.
///
/// O contexto leva o stanza id, o participante original e o conteúdo
/// citado embutido — sem o `quoted_message` embutido os telefones
/// renderizam a resposta sem prévia.
pub async fn send_text_reply(
    client: &Client,
    to: &Jid,
    text: &str,
    quoted_msg_id: &str,
    quoted_sender: &str,
) -> Result<String> {
    // recupera o conteúdo original do banco para embutir na citação
    let quoted = client
        .store()
        .message_raw(quoted_msg_id)
        .ok()
        .flatten()
        .and_then(|raw| wa::Message::decode(raw.as_slice()).ok())
        .map(Box::new);
    let message = wa::Message {
        extended_text_message: Some(Box::new(wa::message::ExtendedTextMessage {
            text: Some(text.to_string()),
            context_info: Some(Box::new(wa::ContextInfo {
                stanza_id: Some(quoted_msg_id.to_string()),
                participant: Some(quoted_sender.to_string()),
                quoted_message: quoted,
                ..Default::default()
            })),
            ..Default::default()
        })),
        ..Default::default()
    };
    send_message(client, to, &message).await
}

// ---------- recibos de retry e acks genéricos ----------

/// Ack simples para recibos e outros nós que exigem confirmação.
pub(crate) async fn send_node_ack(client: &Client, node: &Node) {
    // formato canônico: class é a tag do nó, endereçamento verbatim
    let Some(id) = node.attr_string("id") else {
        return;
    };
    let mut ack = Node::new("ack")
        .attr("class", node.tag.clone())
        .attr("id", id);
    if let Some(from) = node.get_attr("from") {
        ack = ack.attr("to", from.clone());
    }
    if let Some(participant) = node.get_attr("participant") {
        ack = ack.attr("participant", participant.clone());
    }
    if let Some(recipient) = node.get_attr("recipient") {
        ack = ack.attr("recipient", recipient.clone());
    }
    // o whatsmeow copia o type em nós que não são message — o servidor
    // casa o ack por (class, id, type) e reentrega se não bater
    if node.tag != "message" {
        if let Some(t) = node.get_attr("type") {
            ack = ack.attr("type", t.clone());
        }
    }
    let _ = client.send_node(&ack).await;
}

/// Pede ao NOSSO telefone primário que reenvie uma mensagem que não
/// conseguimos descriptografar — whatsmeow `BuildUnavailableMessageRequest`.
/// É a cura de última instância: o primário tem o histórico completo e
/// responde com o conteúdo em peer message cifrada para nós.
pub(crate) async fn send_unavailable_request(client: &Client, meta: &MessageMeta) -> Result<()> {
    use rz_proto::whatsapp::message::peer_data_operation_request_message as pdo;
    use rz_proto::whatsapp::message::PeerDataOperationRequestMessage as Pdo;
    let message = wa::Message {
        protocol_message: Some(Box::new(wa::message::ProtocolMessage {
            r#type: Some(16), // PEER_DATA_OPERATION_REQUEST_MESSAGE
            peer_data_operation_request_message: Some(Pdo {
                peer_data_operation_request_type: Some(4), // PLACEHOLDER_MESSAGE_RESEND
                placeholder_message_resend_request: vec![pdo::PlaceholderMessageResendRequest {
                    message_key: Some(wa::MessageKey {
                        remote_jid: Some(meta.chat.to_string()),
                        id: Some(meta.id.clone()),
                        from_me: Some(meta.from_me),
                        participant: if meta.is_group {
                            Some(meta.sender.to_string())
                        } else {
                            None
                        },
                    }),
                }],
                ..Default::default()
            }),
            ..Default::default()
        })),
        ..Default::default()
    };
    send_peer_message(client, &message, true).await?;
    tracing::info!("placeholder-resend pedido para {}", meta.id);
    Ok(())
}

/// Recibo de retry que NÓS enviamos quando não conseguimos descriptografar
/// uma mensagem. O remetente usa isso para reestabelecer a sessão.
pub(crate) async fn send_retry_receipt(
    client: &Client,
    original_node: &Node,
    meta: &MessageMeta,
    count: u32,
) -> Result<()> {
    if count >= 5 {
        tracing::warn!("desistindo de retry para {}", meta.id);
        return Ok(());
    }
    let device = client.device();
    let registration_id = device.registration_id;
    let reg_bytes = registration_id.to_be_bytes();

    let ts = original_node.attr_string("t").unwrap_or_else(|| "0".into());
    // endereçamento verbatim como no whatsmeow (buildBaseReceipt):
    // to = from original com device, participant/recipient copiados crus
    let mut receipt = Node::new("receipt")
        .attr("type", "retry")
        .attr("id", meta.id.clone());
    if let Some(from) = original_node.get_attr("from") {
        receipt = receipt.attr("to", from.clone());
    }
    if let Some(recipient) = original_node.get_attr("recipient") {
        receipt = receipt.attr("recipient", recipient.clone());
    }
    if let Some(participant) = original_node.get_attr("participant") {
        receipt = receipt.attr("participant", participant.clone());
    }
    receipt = receipt.children(vec![
        Node::new("retry")
            .attr("count", count.to_string())
            .attr("id", meta.id.clone())
            .attr("t", ts.clone())
            .attr("v", "1"),
        Node::new("registration").bytes(reg_bytes.to_vec()),
    ]);
    if meta.is_group && original_node.get_attr("participant").is_none() {
        receipt = receipt.attr("participant", NodeValue::Jid(meta.sender.clone()));
    }

    if count > 1 {
        // inclui identidade + novo prekey para o remetente reestabelecer
        let key_pair = rz_signal::KeyPair::generate();
        let key_id: u32 = (client.store().last_prekey_id().unwrap_or(0) % 16_777_215) + 1;
        let _ = client.store().store_prekey(key_id, &key_pair, false);
        let account_bytes = device.account.clone().unwrap_or_default();
        let keys = Node::new("keys").children(vec![
            Node::new("type").bytes(vec![5u8]),
            Node::new("identity").bytes(device.identity.public.to_vec()),
            Node::new("key").children(vec![
                Node::new("id").bytes(key_id.to_be_bytes()[1..].to_vec()),
                Node::new("value").bytes(key_pair.public.to_vec()),
            ]),
            Node::new("skey").children(vec![
                Node::new("id").bytes(device.signed_pre_key_id.to_be_bytes()[1..].to_vec()),
                Node::new("value").bytes(device.signed_pre_key.public.to_vec()),
                Node::new("signature").bytes(device.signed_pre_key_signature.to_vec()),
            ]),
            Node::new("device-identity").bytes(account_bytes),
        ]);
        receipt = receipt.children({
            let mut c = vec![
                Node::new("retry")
                    .attr("count", count.to_string())
                    .attr("id", meta.id.clone())
                    .attr("t", ts.clone())
                    .attr("v", "1"),
                Node::new("registration").bytes(reg_bytes.to_vec()),
            ];
            c.push(keys);
            c
        });
    }
    client.send_node(&receipt).await
}

/// Trata retry receipt que RECEBEMOS: o outro lado não conseguiu
/// descriptografar uma mensagem nossa. O receipt traz chaves novas —
/// processamos para reestabelecer a sessão — e reenviamos se tivermos
/// o plaintext original guardado.
pub(crate) async fn handle_incoming_retry(client: &Client, node: &Node) {
    let Some(msg_id) = node.attr_string("id") else {
        return;
    };
    let chat = node.attr_string("from").unwrap_or_default();
    tracing::info!("retry receipt completo: {node:?}");

    // ack imediato, sempre
    send_node_ack(client, node).await;

    let Some(from) = node.attr_jid("from") else {
        return;
    };
    let stored = client.store().message_by_id(&msg_id).ok().flatten();
    let original = stored
        .as_ref()
        .and_then(|s| s.raw.as_deref())
        .and_then(|raw| wa::Message::decode(raw).ok());

    if from.is_group() {
        // chaves embutidas: reestabelece sessão com quem pediu
        if let Some(keys) = node.get_child("keys") {
            if let Some(sender) = node.attr_jid("participant") {
                if let Err(e) = process_retry_keys(client, &sender, keys).await {
                    tracing::warn!("falha ao processar keys do retry: {e}");
                }
            }
        }
        if let Some(msg) = original {
            tracing::info!("reenviando {msg_id} para {chat} após retry");
            if let Err(e) = resend_message(client, &from, &msg, &msg_id).await {
                tracing::warn!("falha no reenvio: {e}");
            }
        }
        return;
    }

    let Some(msg) = original else {
        tracing::info!("retry de {msg_id} sem plaintext guardado — nada a reenviar");
        return;
    };
    if let Err(e) = resend_to_device(client, node, &from, &msg, &msg_id, stored.as_ref()).await {
        tracing::warn!("falha no reenvio de {msg_id} para {from}: {e}");
    }
}

/// Reenvio 1:1 pós-retry (whatsmeow handleRetryReceipt): só para o device
/// que pediu, com a sessão recriada quando necessário, `count` no enc e
/// `device_fanout=false` — um fanout completo com o mesmo id é descartado
/// como duplicata pelos devices que já tinham a mensagem.
async fn resend_to_device(
    client: &Client,
    receipt: &Node,
    sender: &Jid,
    message: &wa::Message,
    msg_id: &str,
    stored: Option<&rz_store::StoredMessage>,
) -> Result<()> {
    let own = client.device();
    let own_pn_user = own
        .jid
        .as_deref()
        .and_then(|j| j.parse::<Jid>().ok())
        .map(|j| j.user)
        .unwrap_or_default();
    let own_lid_user = own
        .lid
        .as_deref()
        .and_then(|j| j.parse::<Jid>().ok())
        .map(|j| j.user)
        .unwrap_or_default();
    let retry = receipt.get_child("retry");
    let count: u32 = retry
        .and_then(|r| r.attr_string("count"))
        .and_then(|c| c.parse().ok())
        .unwrap_or(1);
    let ts = retry
        .and_then(|r| r.attr_string("t"))
        .unwrap_or_else(|| chrono_now().to_string());

    // receipt vindo de um device nosso: o conteúdo é a cópia DSM
    let from_me = sender.user == own_pn_user || sender.user == own_lid_user;
    let plaintext = if from_me {
        let destination = receipt
            .attr_string("recipient")
            .or_else(|| stored.map(|s| s.chat_jid.clone()))
            .unwrap_or_default();
        wa::Message {
            device_sent_message: Some(Box::new(wa::message::DeviceSentMessage {
                destination_jid: Some(destination),
                message: Some(Box::new(message.clone())),
                phash: None,
            })),
            message_context_info: message.message_context_info.clone(),
            ..Default::default()
        }
        .encode_to_vec()
    } else {
        message.encode_to_vec()
    };

    // identidade de criptografia: PN vira LID quando mapeado
    let mut enc_jid = sender.clone();
    if sender.server == rz_binary::SERVER_USER {
        if let Ok(Some(lid)) = client.store().lid_for_pn(&sender.user) {
            if let Ok(mut lid_jid) = format!("{lid}@lid").parse::<Jid>() {
                lid_jid.device = sender.device;
                enc_jid = lid_jid;
            }
        }
    }
    let address = enc_jid.signal_address();
    let has_session = client
        .store()
        .session(&address)?
        .is_some_and(|r| r.current.is_some());
    if let Some(keys) = receipt.get_child("keys") {
        process_retry_keys(client, &enc_jid, keys).await?;
        tracing::info!("retry {msg_id}: sessão com {enc_jid} recriada pelas keys do receipt");
    } else if !has_session || count >= 2 {
        let bundles = fetch_prekeys(client, std::slice::from_ref(&enc_jid)).await?;
        for (jid, bundle) in &bundles {
            process_bundle(client, jid, bundle).await?;
        }
        tracing::info!("retry {msg_id}: sessão com {enc_jid} recriada via prekeys do servidor");
    }

    let count_str = count.to_string();
    let mut enc_extra: Vec<(&str, &str)> = vec![("count", count_str.as_str())];
    if let Some(mt) = media_type_of(message) {
        enc_extra.push(("mediatype", mt));
    }
    let (enc, is_pk) = encrypt_for_device(client, &plaintext, sender, &enc_jid, &enc_extra).await?;

    let msg_type = detect_content_type(message);
    let mut node = Node::new("message")
        .attr("to", NodeValue::Jid(sender.clone()))
        .attr("type", if msg_type == "text" { "text" } else { "media" })
        .attr("id", msg_id)
        .attr("t", ts)
        .attr("device_fanout", "false");
    for key in ["participant", "recipient", "edit"] {
        if let Some(v) = receipt.get_attr(key) {
            node = node.attr(key, v.clone());
        }
    }
    let mut children = vec![enc];
    if is_pk {
        if let Some(di) = device_identity_node(client) {
            children.push(di);
        }
    }
    tracing::info!(
        "retry {msg_id}: reenviando só para {sender} (count={count}, pkmsg={is_pk}, dsm={from_me})"
    );
    client.send_node(&node.children(children)).await
}

async fn process_retry_keys(client: &Client, sender: &Jid, keys: &Node) -> Result<()> {
    let identity = keys
        .get_child("identity")
        .and_then(|n| n.content_bytes().map(<[u8]>::to_vec))
        .ok_or_else(|| ClientError::Internal("retry keys sem identity".into()))?;
    let signed_value = keys
        .get_child("skey")
        .and_then(|n| n.get_child("value"))
        .and_then(|n| n.content_bytes().map(<[u8]>::to_vec))
        .ok_or_else(|| ClientError::Internal("retry keys sem skey".into()))?;
    let signed_id = keys
        .get_child("skey")
        .and_then(|n| n.get_child("id"))
        .and_then(|n| n.content_bytes().map(<[u8]>::to_vec))
        .map(|b| {
            let mut buf = [0u8; 4];
            buf[4 - b.len()..].copy_from_slice(&b);
            u32::from_be_bytes(buf)
        })
        .ok_or_else(|| ClientError::Internal("retry keys sem skey id".into()))?;
    let signature = keys
        .get_child("skey")
        .and_then(|n| n.get_child("signature"))
        .and_then(|n| n.content_bytes().map(<[u8]>::to_vec));
    let (one_time, one_time_id) = keys.get_child("key").map_or((None, None), |k| {
        (
            k.get_child("value")
                .and_then(|v| v.content_bytes().map(<[u8]>::to_vec)),
            k.get_child("id")
                .and_then(|v| v.content_bytes().map(<[u8]>::to_vec))
                .map(|b| {
                    let mut buf = [0u8; 4];
                    buf[4 - b.len()..].copy_from_slice(&b);
                    u32::from_be_bytes(buf)
                }),
        )
    });
    let signed_sig: [u8; 64] = signature
        .and_then(|s| s.try_into().ok())
        .unwrap_or([0u8; 64]);
    let bundle = crate::prekey::PreKeyBundle {
        registration_id: 0, // vem no irmão registration — o X3DH não depende dele
        device_id: sender.device as u32,
        pre_key: match (one_time_id, one_time) {
            (Some(id), Some(pk)) => {
                let pk: Option<[u8; 32]> = pk.try_into().ok();
                pk.map(|pk| (id, pk))
            }
            _ => None,
        },
        signed_pre_key_id: signed_id,
        signed_pre_key: signed_value
            .try_into()
            .map_err(|_| ClientError::Internal("skey inválida".into()))?,
        signed_pre_key_signature: signed_sig,
        identity: identity
            .try_into()
            .map_err(|_| ClientError::Internal("identity inválida".into()))?,
    };
    process_bundle(client, sender, &bundle).await
}

/// Reenvia uma mensagem preservando o id original (fluxo de retry).
async fn resend_message(client: &Client, to: &Jid, message: &wa::Message, id: &str) -> Result<()> {
    // a lógica de fanout é a mesma do envio normal; o id precisa ser o
    // original para o destinatário correlacionar com a mensagem que falhou
    let own = client.device();
    let own_jid_str = own.jid.clone().ok_or(ClientError::NotPaired)?;
    let own_jid: Jid = own_jid_str
        .parse()
        .map_err(|_| ClientError::Internal("jid próprio inválido".into()))?;
    let own_lid_jid: Option<Jid> = own.lid.as_deref().and_then(|l| l.parse().ok());
    // grupos não usam fanout 1:1 — o reenvio precisa ser por sender keys,
    // preservando o id para o destinatário correlacionar com a falha
    if to.is_group() {
        return send_group_message_inner(
            client,
            to,
            message,
            &own_jid,
            own_lid_jid.as_ref(),
            id,
            false,
        )
        .await
        .map(|_| ());
    }
    let plaintext = prost::Message::encode_to_vec(message);
    let dsm = wa::Message {
        device_sent_message: Some(Box::new(wa::message::DeviceSentMessage {
            destination_jid: Some(to.to_string()),
            message: Some(Box::new(message.clone())),
            phash: None,
        })),
        ..Default::default()
    };
    let dsm_plaintext = dsm.encode_to_vec();
    let targets = vec![to.to_non_ad(), own_jid.to_non_ad()];
    let mut devices = get_user_devices(client, &targets).await?;
    devices.sort();
    devices.dedup();
    let enc_extra: &[(&str, &str)] = match media_type_of(message) {
        Some(mt) => &[("mediatype", mt)],
        None => &[],
    };
    let (participant_nodes, any_pkmsg) = encrypt_fanout(
        client,
        &devices,
        &plaintext,
        Some(&dsm_plaintext),
        &own_jid,
        own_lid_jid.as_ref(),
        enc_extra,
    )
    .await?;
    let msg_type = detect_content_type(message);
    let node = Node::new("message")
        .attr("id", id)
        .attr("type", if msg_type == "text" { "text" } else { "media" })
        .attr("to", NodeValue::Jid(to.clone()));
    let mut children = vec![Node::new("participants").children(participant_nodes)];
    if any_pkmsg {
        children.extend(device_identity_node(client));
    }
    client.send_node(&node.children(children)).await?;
    Ok(())
}

// ---------- extração e download de mídia ----------

pub(crate) struct MediaInfo {
    direct_path: String,
    media_key: Vec<u8>,
    file_enc_sha256: Vec<u8>,
    file_sha256: Vec<u8>,
    mimetype: String,
    media_type: crate::media::MediaType,
}

macro_rules! media_from {
    ($msg:expr, $field:ident, $mtype:expr) => {
        $msg.$field.as_ref().and_then(|m| {
            Some(MediaInfo {
                direct_path: m.direct_path.clone()?,
                media_key: m.media_key.clone().unwrap_or_default(),
                file_enc_sha256: m.file_enc_sha256.clone().unwrap_or_default(),
                file_sha256: m.file_sha256.clone().unwrap_or_default(),
                mimetype: m.mimetype.clone().unwrap_or_default(),
                media_type: $mtype,
            })
        })
    };
}

pub(crate) fn extract_media_info(msg: &wa::Message) -> Option<MediaInfo> {
    use crate::media::MediaType as MT;
    let msg = unwrap_message(msg);
    let msg = msg
        .device_sent_message
        .as_ref()
        .and_then(|dsm| dsm.message.as_deref())
        .unwrap_or(msg);
    media_from!(msg, image_message, MT::Image)
        .or_else(|| media_from!(msg, video_message, MT::Video))
        .or_else(|| media_from!(msg, audio_message, MT::Audio))
        .or_else(|| media_from!(msg, document_message, MT::Document))
        .or_else(|| media_from!(msg, sticker_message, MT::Image))
}

pub(crate) fn extract_sticker_audio_info(msg: &wa::Message) -> Option<MediaInfo> {
    use crate::media::MediaType as MT;
    let msg = unwrap_message(msg);
    let msg = msg
        .device_sent_message
        .as_ref()
        .and_then(|dsm| dsm.message.as_deref())
        .unwrap_or(msg);
    let sticker = msg.sticker_message.as_ref()?;
    let wa::message::sticker_message::Audio::AudioMessage(audio) = sticker.audio.as_ref()?;
    Some(MediaInfo {
        direct_path: audio.direct_path.clone()?,
        media_key: audio.media_key.clone().unwrap_or_default(),
        file_enc_sha256: audio.file_enc_sha256.clone().unwrap_or_default(),
        file_sha256: audio.file_sha256.clone().unwrap_or_default(),
        mimetype: audio
            .mimetype
            .clone()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "audio/ogg".into()),
        media_type: MT::Audio,
    })
}

/// Extrai os JIDs mencionados (`context_info.mentioned_jid`) do protobuf cru de
/// uma mensagem `WhatsApp`, se houver.
pub fn extract_mentioned_jids(raw: &[u8]) -> Vec<String> {
    let Ok(msg) = wa::Message::decode(raw) else {
        return Vec::new();
    };
    let msg = unwrap_message(&msg);
    let msg = msg
        .device_sent_message
        .as_ref()
        .and_then(|dsm| dsm.message.as_deref())
        .unwrap_or(msg);
    let ci = msg
        .extended_text_message
        .as_ref()
        .and_then(|m| m.context_info.as_ref())
        .or_else(|| {
            msg.image_message
                .as_ref()
                .and_then(|m| m.context_info.as_ref())
        })
        .or_else(|| {
            msg.video_message
                .as_ref()
                .and_then(|m| m.context_info.as_ref())
        })
        .or_else(|| {
            msg.document_message
                .as_ref()
                .and_then(|m| m.context_info.as_ref())
        })
        .or_else(|| {
            msg.audio_message
                .as_ref()
                .and_then(|m| m.context_info.as_ref())
        })
        .or_else(|| {
            msg.sticker_message
                .as_ref()
                .and_then(|m| m.context_info.as_ref())
        });
    ci.map(|c| c.mentioned_jid.clone()).unwrap_or_default()
}

/// Baixa a faixa de áudio embutida em um `StickerMessage`, se presente,
/// salvando em `<media_dir>/<safe_id>.sticker-audio.<ext>`.
pub async fn download_sticker_audio_if_present(
    client: &Client,
    raw: &[u8],
    msg_id: &str,
) -> Result<Option<String>> {
    let msg = wa::Message::decode(raw).map_err(|_| ClientError::ProtoDecode)?;
    let Some(info) = extract_sticker_audio_info(&msg) else {
        return Ok(None);
    };
    download_sticker_audio(client, &info, msg_id)
        .await
        .map(Some)
}

async fn download_sticker_audio(client: &Client, info: &MediaInfo, msg_id: &str) -> Result<String> {
    let ext = safe_media_extension(&info.mimetype);
    let safe_id = sanitize_filename_stem(msg_id);
    let dir = client.media_dir().to_path_buf();
    let _ = ensure_private_media_dir(&dir);
    let path = dir.join(format!("{safe_id}.sticker-audio.{ext}"));
    if path.exists() {
        return Ok(path.to_string_lossy().into_owned());
    }
    let mut last_err = None;
    let mut data = None;
    for attempt in 0..3 {
        if attempt > 0 {
            tokio::time::sleep(std::time::Duration::from_secs(2 * attempt)).await;
        }
        match crate::media::download_media(
            client,
            &info.direct_path,
            info.media_type,
            &info.media_key,
            &info.file_enc_sha256,
            &info.file_sha256,
        )
        .await
        {
            Ok(d) => {
                data = Some(d);
                break;
            }
            Err(e) => last_err = Some(e),
        }
    }
    let Some(data) = data else {
        return Err(last_err.unwrap_or(ClientError::Internal(
            "download de áudio do sticker falhou".into(),
        )));
    };
    std::fs::write(&path, data)
        .map_err(|e| ClientError::Internal(format!("grava áudio do sticker: {e}")))?;
    restrict_media_file(&path);
    Ok(path.to_string_lossy().into_owned())
}

/// Teste/diagnóstico: baixa a mídia de uma mensagem crua protobuf.
pub async fn debug_download_media(client: &Client, raw: &[u8], msg_id: &str) -> Result<String> {
    let msg = wa::Message::decode(raw).map_err(|_| ClientError::ProtoDecode)?;
    if let Some(sa) = extract_sticker_audio_info(&msg) {
        let _ = download_sticker_audio(client, &sa, msg_id).await;
    }
    let info = extract_media_info(&msg)
        .ok_or_else(|| ClientError::Internal("mensagem sem mídia".into()))?;
    download_message_media(client, &info, msg_id).await
}

async fn download_message_media(client: &Client, info: &MediaInfo, msg_id: &str) -> Result<String> {
    // CDN oscila — whatsmeow também tenta de novo antes de desistir
    let mut last_err = None;
    let mut data = None;
    for attempt in 0..3 {
        if attempt > 0 {
            tokio::time::sleep(std::time::Duration::from_secs(2 * attempt)).await;
        }
        match crate::media::download_media(
            client,
            &info.direct_path,
            info.media_type,
            &info.media_key,
            &info.file_enc_sha256,
            &info.file_sha256,
        )
        .await
        {
            Ok(d) => {
                data = Some(d);
                break;
            }
            Err(e) => last_err = Some(e),
        }
    }
    let Some(data) = data else {
        return Err(last_err.unwrap_or(ClientError::Internal("download falhou".into())));
    };
    let ext = safe_media_extension(&info.mimetype);
    let safe_id = sanitize_filename_stem(msg_id);
    let dir = client.media_dir().to_path_buf();
    let _ = ensure_private_media_dir(&dir);
    let path = dir.join(format!("{safe_id}.{ext}"));
    std::fs::write(&path, data).map_err(|e| ClientError::Internal(format!("grava mídia: {e}")))?;
    restrict_media_file(&path);
    // stickers webp não decodificam no renderer — transcodifica para png;
    // animados viram o primeiro frame (melhor que nada)
    if ext == "webp" {
        let png = dir.join(format!("{safe_id}.png"));
        let path2 = path.clone();
        let png2 = png.clone();
        let converted = tokio::task::spawn_blocking(move || {
            let ok_ff = std::process::Command::new("ffmpeg")
                .args(["-y", "-loglevel", "quiet", "-i"])
                .arg(&path2)
                .args(["-frames:v", "1"])
                .arg(&png2)
                .output()
                .is_ok_and(|o| o.status.success());
            if ok_ff && png2.exists() {
                return true;
            }
            // fallback para stickers WebP animados (ffmpeg falha em ANMF)
            std::process::Command::new("python3")
                .args([
                    "-c",
                    "import sys; from PIL import Image; Image.open(sys.argv[1]).convert('RGBA').save(sys.argv[2])",
                ])
                .arg(&path2)
                .arg(&png2)
                .output()
                .is_ok_and(|o| o.status.success())
        })
        .await
        .unwrap_or(false);
        if converted && png.exists() {
            restrict_media_file(&png);
            return Ok(png.to_string_lossy().into_owned());
        }
    }
    // vídeos baixados sob demanda também precisam de thumbnail para aparecerem
    // no chat e nos Status
    if matches!(ext, "mp4" | "mov" | "mkv" | "webm") {
        let thumb = dir.join(format!("{safe_id}.thumb.jpg"));
        if !thumb.exists() {
            let path2 = path.clone();
            let thumb2 = thumb.clone();
            let ok = tokio::task::spawn_blocking(move || {
                std::process::Command::new("ffmpeg")
                    .args(["-y", "-loglevel", "quiet", "-i"])
                    .arg(&path2)
                    .args(["-vframes", "1", "-q:v", "4"])
                    .arg(&thumb2)
                    .output()
                    .is_ok_and(|o| o.status.success())
            })
            .await
            .unwrap_or(false);
            if ok && thumb.exists() {
                restrict_media_file(&thumb);
            }
        }
    }
    Ok(path.to_string_lossy().into_owned())
}

/// Busca o assunto do grupo uma única vez por conversa.
fn maybe_fetch_group_subject(client: &Client, group: &Jid) {
    let key = format!("groupmeta:{group}");
    if client.store().kv_get(&key).ok().flatten().is_some() {
        return;
    }
    let _ = client.store().kv_set(&key, b"1");
    let client = client.clone();
    let group = group.clone();
    tokio::spawn(async move {
        if let Ok(subject) = fetch_group_subject(&client, &group).await {
            let _ = client
                .store()
                .upsert_chat(&group.to_string(), Some(&subject), 0);
        }
    });
}

/// Atualiza os metadados do grupo: assunto no chat e mapeamentos LID dos
/// participantes. Chamado quando chega notification w:gp2.
pub async fn refresh_group_meta(client: &Client, group: &Jid) {
    if let Ok(subject) = fetch_group_subject(client, group).await {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs() as i64);
        let _ = client
            .store()
            .upsert_chat(&group.to_string(), Some(&subject), now);
    }
    // participantes trazem os pares PN/LID embutidos
    let _ = get_group_participants(client, group).await;
}

/// IQ de metadados do grupo — extrai apenas o assunto.
async fn fetch_group_subject(client: &Client, group: &Jid) -> Result<String> {
    let query = Node::new("query").attr("request", "interactive");
    let resp = client
        .send_iq("w:g2", "get", &group.to_non_ad(), vec![query])
        .await?;
    let group_node = resp
        .get_child("group")
        .ok_or_else(|| ClientError::Internal("resposta sem group".into()))?;
    group_node
        .attr_string("subject")
        .ok_or_else(|| ClientError::Internal("grupo sem subject".into()))
}

/// Retorna a lista de participantes (JIDs) de um grupo.
pub async fn group_members(client: &Client, group: &Jid) -> Result<Vec<Jid>> {
    get_group_participants(client, group).await
}

/// Altera o nome (subject) de um grupo via IQ `w:g2` e atualiza o banco local.
pub async fn set_group_subject(client: &Client, group: &Jid, subject: &str) -> Result<()> {
    let trimmed = subject.trim();
    if trimmed.is_empty() {
        return Err(ClientError::Internal("nome do grupo vazio".into()));
    }
    let subj = Node::new("subject").bytes(trimmed.as_bytes().to_vec());
    let _ = client
        .send_iq("w:g2", "set", &group.to_non_ad(), vec![subj])
        .await?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);
    let _ = client
        .store()
        .upsert_chat(&group.to_non_ad().to_string(), Some(trimmed), now);
    Ok(())
}

/// Publica um Status (Story) de texto para `status@broadcast` e registra localmente.
pub async fn post_text_status(client: &Client, text: &str) -> Result<String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err(ClientError::Internal("texto do status vazio".into()));
    }
    let status_jid = Jid::new("status", "broadcast");
    let msg = wa::Message {
        extended_text_message: Some(Box::new(wa::message::ExtendedTextMessage {
            text: Some(trimmed.into()),
            background_argb: Some(0xFF4C_3F7A),
            text_argb: Some(0xFFF8_F8F2),
            ..Default::default()
        })),
        ..Default::default()
    };
    let id = match send_message(client, &status_jid, &msg).await {
        Ok(id) => id,
        Err(e) => {
            tracing::warn!(
                "envio de status para status@broadcast falhou ({e}); salvando rascunho local"
            );
            format!(
                "LOCALST{}",
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| d.as_millis())
            )
        }
    };
    let own_jid = client
        .device()
        .jid
        .unwrap_or_else(|| "me@s.whatsapp.net".into());
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);
    let _ = client.store().insert_message(&rz_store::StoredMessage {
        msg_id: id.clone(),
        chat_jid: "status@broadcast".into(),
        sender: own_jid,
        ts: now,
        from_me: true,
        kind: "text".into(),
        body: Some(trimmed.to_string()),
        status: "sent".into(),
        media_path: None,
        quoted_id: None,
        quoted_body: None,
        reactions: None,
        raw: None,
    });
    Ok(id)
}

/// Publica um Status (Story) de imagem para `status@broadcast` e registra localmente.
pub async fn post_image_status(
    client: &Client,
    data: &[u8],
    mimetype: &str,
    caption: Option<&str>,
    local_path: &str,
) -> Result<String> {
    let status_jid = Jid::new("status", "broadcast");
    let id = match send_image(client, &status_jid, data, mimetype, caption).await {
        Ok(id) => id,
        Err(e) => {
            tracing::warn!("envio de imagem de status falhou ({e}); salvando local");
            format!(
                "LOCALST{}",
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| d.as_millis())
            )
        }
    };
    let own_jid = client
        .device()
        .jid
        .unwrap_or_else(|| "me@s.whatsapp.net".into());
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);
    let _ = client.store().insert_message(&rz_store::StoredMessage {
        msg_id: id.clone(),
        chat_jid: "status@broadcast".into(),
        sender: own_jid,
        ts: now,
        from_me: true,
        kind: "image".into(),
        body: caption.map(std::string::ToString::to_string),
        status: "sent".into(),
        media_path: Some(local_path.to_string()),
        quoted_id: None,
        quoted_body: None,
        reactions: None,
        raw: None,
    });
    Ok(id)
}

// ---------- envio de mídia ----------

/// Envia uma imagem (jpeg/png) com legenda opcional.
pub async fn send_image(
    client: &Client,
    to: &Jid,
    data: &[u8],
    mimetype: &str,
    caption: Option<&str>,
) -> Result<String> {
    let up = crate::media::upload_media(client, data, crate::media::MediaType::Image).await?;
    let message = wa::Message {
        image_message: Some(Box::new(wa::message::ImageMessage {
            url: Some(up.url),
            mimetype: Some(mimetype.into()),
            caption: caption.map(std::convert::Into::into),
            file_sha256: Some(up.file_sha256),
            file_length: Some(up.file_length),
            media_key: Some(up.media_key),
            file_enc_sha256: Some(up.file_enc_sha256),
            direct_path: Some(up.direct_path),
            ..Default::default()
        })),
        ..Default::default()
    };
    send_message(client, to, &message).await
}

/// Envia um vídeo com thumbnail e dimensões — extrai com ffmpeg quando
/// disponível; sem ele o vídeo ainda vai, só sem preview na bolha do
/// destinatário.
pub async fn send_video(
    client: &Client,
    to: &Jid,
    data: &[u8],
    mimetype: &str,
    caption: Option<&str>,
) -> Result<String> {
    let probe_data = data.to_vec();
    let probe_dir = client.media_dir().to_path_buf();
    let probe = tokio::task::spawn_blocking(move || probe_video(&probe_data, &probe_dir))
        .await
        .unwrap_or((0, 0, 0, None));
    let (width, height, seconds, thumbnail) = probe;
    let up = crate::media::upload_media(client, data, crate::media::MediaType::Video).await?;
    let key_ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);
    let message = wa::Message {
        video_message: Some(Box::new(wa::message::VideoMessage {
            url: Some(up.url),
            mimetype: Some(mimetype.into()),
            caption: caption.map(std::convert::Into::into),
            file_sha256: Some(up.file_sha256),
            file_length: Some(up.file_length),
            media_key: Some(up.media_key),
            file_enc_sha256: Some(up.file_enc_sha256),
            media_key_timestamp: Some(key_ts),
            direct_path: Some(up.direct_path),
            seconds: if seconds > 0 { Some(seconds) } else { None },
            width: if width > 0 { Some(width) } else { None },
            height: if height > 0 { Some(height) } else { None },
            jpeg_thumbnail: thumbnail.clone(),
            ..Default::default()
        })),
        ..Default::default()
    };
    let id = send_message(client, to, &message).await?;
    // a bolha local mostra o mesmo preview que o destinatário vê
    if let Some(thumb) = thumbnail {
        let dir = client.media_dir();
        let _ = std::fs::create_dir_all(dir);
        let _ = std::fs::write(dir.join(format!("{id}.thumb.jpg")), thumb);
    }
    Ok(id)
}

/// Envia um GIF animado (no protocolo `WhatsApp` é um `VideoMessage` MP4 com `gif_playback = true`).
pub async fn send_gif(
    client: &Client,
    to: &Jid,
    mp4_data: &[u8],
    caption: Option<&str>,
) -> Result<String> {
    let probe_data = mp4_data.to_vec();
    let probe_dir = client.media_dir().to_path_buf();
    let probe = tokio::task::spawn_blocking(move || probe_video(&probe_data, &probe_dir))
        .await
        .unwrap_or((0, 0, 0, None));
    let (width, height, seconds, thumbnail) = probe;
    let up = crate::media::upload_media(client, mp4_data, crate::media::MediaType::Video).await?;
    let key_ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);
    let message = wa::Message {
        video_message: Some(Box::new(wa::message::VideoMessage {
            url: Some(up.url),
            mimetype: Some("video/mp4".into()),
            caption: caption.map(std::convert::Into::into),
            file_sha256: Some(up.file_sha256),
            file_length: Some(up.file_length),
            media_key: Some(up.media_key),
            file_enc_sha256: Some(up.file_enc_sha256),
            media_key_timestamp: Some(key_ts),
            direct_path: Some(up.direct_path),
            seconds: if seconds > 0 { Some(seconds) } else { None },
            width: if width > 0 { Some(width) } else { None },
            height: if height > 0 { Some(height) } else { None },
            gif_playback: Some(true),
            jpeg_thumbnail: thumbnail.clone(),
            ..Default::default()
        })),
        ..Default::default()
    };
    let id = send_message(client, to, &message).await?;
    if let Some(thumb) = thumbnail {
        let dir = client.media_dir();
        let _ = std::fs::create_dir_all(dir);
        let _ = std::fs::write(dir.join(format!("{id}.thumb.jpg")), thumb);
    }
    Ok(id)
}

/// Envia uma figurinha (WebP).
pub async fn send_sticker(client: &Client, to: &Jid, webp_data: &[u8]) -> Result<String> {
    let up = crate::media::upload_media(client, webp_data, crate::media::MediaType::Image).await?;
    let key_ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);
    let message = wa::Message {
        sticker_message: Some(Box::new(wa::message::StickerMessage {
            url: Some(up.url),
            mimetype: Some("image/webp".into()),
            file_sha256: Some(up.file_sha256),
            file_length: Some(up.file_length),
            media_key: Some(up.media_key),
            file_enc_sha256: Some(up.file_enc_sha256),
            media_key_timestamp: Some(key_ts),
            direct_path: Some(up.direct_path),
            width: Some(512),
            height: Some(512),
            ..Default::default()
        })),
        ..Default::default()
    };
    send_message(client, to, &message).await
}

/// Extrai dimensões/duração/thumbnail do vídeo com ffprobe/ffmpeg.
/// Falha silenciosa: (0, 0, 0, None) significa "sem metadata".
fn probe_video(data: &[u8], media_dir: &std::path::Path) -> (u32, u32, u32, Option<Vec<u8>>) {
    let uniq = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let tmp_dir = media_dir.join(".tmp");
    if ensure_private_media_dir(&tmp_dir).is_err() {
        return (0, 0, 0, None);
    }
    let tmp = tmp_dir.join(format!("rz-video-{}-{uniq}.mp4", std::process::id()));
    if std::fs::write(&tmp, data).is_err() {
        return (0, 0, 0, None);
    }
    restrict_media_file(&tmp);
    let probe_out = std::process::Command::new("ffprobe")
        .args([
            "-v",
            "quiet",
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=width,height:format=duration",
            "-of",
            "json",
            "--",
        ])
        .arg(&tmp)
        .output()
        .ok();
    let mut width = 0u32;
    let mut height = 0u32;
    let mut seconds = 0u32;
    if let Some(out) = probe_out {
        if let Ok(json) = serde_json::from_slice::<serde_json::Value>(&out.stdout) {
            if let Some(st) = json
                .get("streams")
                .and_then(|s| s.as_array())
                .and_then(|a| a.first())
            {
                width = st
                    .get("width")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(0) as u32;
                height = st
                    .get("height")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(0) as u32;
            }
            if let Some(fmt) = json.get("format") {
                seconds = fmt
                    .get("duration")
                    .and_then(|v| v.as_str())
                    .and_then(|s| s.parse::<f64>().ok())
                    .unwrap_or(0.0) as u32;
            }
        }
    }
    // thumbnail: primeiro frame escalado — whatsapp usa jpeg pequeno
    let thumb_path = tmp_dir.join(format!("rz-thumb-{}-{uniq}.jpg", std::process::id()));
    let thumb_ok = std::process::Command::new("ffmpeg")
        .args(["-y", "-loglevel", "quiet", "-i"])
        .arg(&tmp)
        .args(["-frames:v", "1", "-vf", "scale=320:-2"])
        .arg(&thumb_path)
        .output()
        .is_ok_and(|o| o.status.success());
    let thumbnail = if thumb_ok {
        std::fs::read(&thumb_path).ok()
    } else {
        None
    };
    let _ = std::fs::remove_file(&tmp);
    let _ = std::fs::remove_file(&thumb_path);
    (width, height, seconds, thumbnail)
}

/// Sanitiza identificadores de mensagem para uso seguro como nome de arquivo
/// (previne path traversal via `/` ou `..`).
pub(crate) fn sanitize_filename_stem(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .take(96)
        .collect();
    if cleaned.is_empty() {
        use sha2::{Digest, Sha256};
        let digest = Sha256::digest(raw.as_bytes());
        digest[..12].iter().fold(String::new(), |mut acc, b| {
            let _ = write!(acc, "{b:02x}");
            acc
        })
    } else {
        cleaned
    }
}

/// Mapeia mimetype controlado por terceiros para uma whitelist fechada de
/// extensões seguras (nunca gera `.desktop`, `.sh`, separadores de caminho etc.).
pub(crate) fn safe_media_extension(mimetype: &str) -> &'static str {
    let base = mimetype
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    match base.as_str() {
        "image/jpeg" | "image/jpg" => "jpg",
        "image/png" => "png",
        "image/webp" => "webp",
        "image/gif" => "gif",
        "video/mp4" => "mp4",
        "video/webm" => "webm",
        "video/3gpp" => "3gp",
        "audio/ogg" | "audio/opus" => "ogg",
        "audio/mpeg" | "audio/mp3" => "mp3",
        "audio/mp4" | "audio/aac" | "audio/m4a" => "m4a",
        "audio/wav" | "audio/x-wav" => "wav",
        "application/pdf" => "pdf",
        "text/plain" => "txt",
        "text/csv" | "text/comma-separated-values" => "csv",
        "application/x-ofx" | "application/ofx" => "ofx",
        "application/json" => "json",
        "application/xml" | "text/xml" => "xml",
        "text/vcard" | "text/x-vcard" => "vcf",
        "application/zip" => "zip",
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document" => "docx",
        "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet" => "xlsx",
        "application/vnd.openxmlformats-officedocument.presentationml.presentation" => "pptx",
        _ => "bin",
    }
}

fn ensure_private_media_dir(dir: &std::path::Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

fn restrict_media_file(path: &std::path::Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    let _ = path;
}

/// Envia um documento/arquivo qualquer.
pub async fn send_document(
    client: &Client,
    to: &Jid,
    data: &[u8],
    mimetype: &str,
    filename: &str,
    caption: Option<&str>,
) -> Result<String> {
    let up = crate::media::upload_media(client, data, crate::media::MediaType::Document).await?;
    let message = wa::Message {
        document_message: Some(Box::new(wa::message::DocumentMessage {
            url: Some(up.url),
            mimetype: Some(mimetype.into()),
            caption: caption.map(std::convert::Into::into),
            file_sha256: Some(up.file_sha256),
            file_length: Some(up.file_length),
            media_key: Some(up.media_key),
            file_enc_sha256: Some(up.file_enc_sha256),
            direct_path: Some(up.direct_path),
            file_name: Some(filename.into()),
            ..Default::default()
        })),
        ..Default::default()
    };
    send_message(client, to, &message).await
}

/// Envia áudio/voz. `ptt` true = mensagem de voz (bola de áudio).
pub async fn send_audio(
    client: &Client,
    to: &Jid,
    data: &[u8],
    mimetype: &str,
    ptt: bool,
) -> Result<String> {
    let up = crate::media::upload_media(client, data, crate::media::MediaType::Audio).await?;
    let message = wa::Message {
        audio_message: Some(Box::new(wa::message::AudioMessage {
            url: Some(up.url),
            mimetype: Some(mimetype.into()),
            file_sha256: Some(up.file_sha256),
            file_length: Some(up.file_length),
            media_key: Some(up.media_key),
            file_enc_sha256: Some(up.file_enc_sha256),
            direct_path: Some(up.direct_path),
            ptt: Some(ptt),
            ..Default::default()
        })),
        ..Default::default()
    };
    send_message(client, to, &message).await
}

/// Envia reação a uma mensagem.
pub async fn send_reaction(
    client: &Client,
    to: &Jid,
    target_msg_id: &str,
    target_sender: &Jid,
    emoji: &str,
    from_me: bool,
) -> Result<String> {
    let message = wa::Message {
        reaction_message: Some(wa::message::ReactionMessage {
            key: Some(wa::MessageKey {
                remote_jid: Some(to.to_string()),
                id: Some(target_msg_id.into()),
                from_me: Some(from_me),
                participant: if to.is_group() {
                    Some(target_sender.to_string())
                } else {
                    None
                },
            }),
            text: Some(emoji.into()),
            sender_timestamp_ms: Some(
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| d.as_millis() as i64),
            ),
            ..Default::default()
        }),
        ..Default::default()
    };
    let id = send_message(client, to, &message).await?;
    // a cópia DSM não volta para o device que enviou — sem isso nossa
    // própria reação nunca apareceria na UI. emoji vazio = remover
    let own = client.device().jid.unwrap_or_default();
    let _ = client
        .store()
        .message_set_reaction(target_msg_id, &own, emoji);
    client.emit(Event::Reaction {
        chat: crate::message::canonical_chat_jid(client, to),
        target_msg_id: target_msg_id.into(),
        sender: own,
        emoji: emoji.into(),
    });
    Ok(id)
}

/// Marca mensagens como lidas — receipt type=read com lista de ids.
pub async fn send_read_receipt(
    client: &Client,
    chat: &Jid,
    ids: &[String],
    sender: Option<&Jid>,
) -> Result<()> {
    if ids.is_empty() {
        return Ok(());
    }
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let mut node = Node::new("receipt")
        .attr("id", ids[0].clone())
        .attr("type", "read")
        .attr("to", NodeValue::Jid(chat.clone()))
        .attr("t", ts.to_string());
    if let Some(sender) = sender {
        if chat.is_group() {
            node = node.attr("participant", NodeValue::Jid(sender.to_non_ad()));
        }
    }
    if ids.len() > 1 {
        let items: Vec<Node> = ids[1..]
            .iter()
            .map(|id| Node::new("item").attr("id", id.clone()))
            .collect();
        node = node.children(vec![Node::new("list").children(items)]);
    }
    client.send_node(&node).await
}

/// Atualiza presença online/offline. Deve ser chamado ao menos uma vez
/// após conectar — leva o pushname para os outros usuários.
pub async fn send_presence(client: &Client, available: bool) -> Result<()> {
    let mut node = Node::new("presence").attr(
        "type",
        if available {
            "available"
        } else {
            "unavailable"
        },
    );
    if available {
        // o servidor ignora `<presence type="available"/>` sem atributo `name`
        // (whatsmeow presence.go) — garante fallback em contas recém-pareadas
        let name = client
            .store()
            .kv_get("pushname")
            .ok()
            .flatten()
            .map(|b| String::from_utf8_lossy(&b).trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "Pulso".to_string());
        node = node.attr("name", name);
    }
    client.send_node(&node).await
}

/// Envia indicador de digitação (chatstate).
///
/// Assina presença de um contato — sem isso o servidor não nos manda
/// quando ele fica online nem os chatstates de digitação. whatsmeow
/// envia um tctoken anti-spam quando tem; contatos com conversa ativa
/// costumam funcionar sem.
pub async fn subscribe_presence(client: &Client, jid: &Jid) -> Result<()> {
    let node = Node::new("presence")
        .attr("type", "subscribe")
        .attr("to", NodeValue::Jid(jid.to_non_ad()));
    client.send_node(&node).await
}

pub async fn send_typing(client: &Client, chat: &Jid, typing: bool) -> Result<()> {
    send_typing_state(client, chat, if typing { "composing" } else { "paused" }).await
}

/// Envia estado de digitação/gravação (`composing`, `paused` ou `recording`).
pub async fn send_typing_state(client: &Client, chat: &Jid, state: &str) -> Result<()> {
    let child = match state {
        "recording" => Node::new("composing").attr("media", "audio"),
        "composing" => Node::new("composing"),
        _ => Node::new("paused"),
    };
    let node = Node::new("chatstate")
        .attr("to", NodeValue::Jid(chat.clone()))
        .children(vec![child]);
    client.send_node(&node).await
}

/// Resultado da verificação de existência de um número no `WhatsApp` via `usync`.
#[derive(Clone, Debug)]
pub struct CheckedNumber {
    pub query: String,
    pub exists: bool,
    pub jid: Option<String>,
}

/// Verifica se números existem no `WhatsApp` via IQ `usync` (`<contact/>`),
/// tratando a ambiguidade do 9º dígito em números móveis brasileiros.
pub async fn check_numbers(client: &Client, numbers: &[String]) -> Result<Vec<CheckedNumber>> {
    let mut users: Vec<Node> = Vec::new();
    let mut normalized_queries: Vec<(String, Vec<String>)> = Vec::new();
    for raw in numbers {
        let digits: String = raw.chars().filter(char::is_ascii_digit).collect();
        if digits.is_empty() {
            normalized_queries.push((raw.clone(), Vec::new()));
            continue;
        }
        let mut forms = vec![format!("+{digits}")];
        if digits.len() == 13 && digits.starts_with("55") {
            forms.push(format!("+{}{}", &digits[..4], &digits[5..]));
        }
        for f in &forms {
            users.push(
                Node::new("user").children(vec![Node::new("contact").bytes(f.as_bytes().to_vec())]),
            );
        }
        normalized_queries.push((raw.clone(), forms));
    }
    if users.is_empty() {
        return Ok(normalized_queries
            .into_iter()
            .map(|(query, _)| CheckedNumber {
                query,
                exists: false,
                jid: None,
            })
            .collect());
    }
    let server = Jid::new("", rz_binary::SERVER_USER);
    let sid = format!("{}-chk", client.next_request_id());
    let query = Node::new("usync")
        .attr("sid", sid)
        .attr("mode", "query")
        .attr("last", "true")
        .attr("index", "0")
        .attr("context", "interactive")
        .children(vec![
            Node::new("query").children(vec![Node::new("contact"), Node::new("lid")]),
            Node::new("list").children(users),
        ]);
    let resp = client.send_iq("usync", "get", &server, vec![query]).await?;
    let mut found: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    if let Some(list) = resp.get_child("usync").and_then(|u| u.get_child("list")) {
        for user in list.child_nodes() {
            if user.tag != "user" {
                continue;
            }
            let jid_str = user.attr_string("jid").unwrap_or_default();
            let Some(contact) = user.get_child("contact") else {
                continue;
            };
            let is_in = contact.attr_string("type").as_deref() == Some("in");
            let phone = contact
                .content_bytes()
                .map(|b| String::from_utf8_lossy(b).into_owned())
                .unwrap_or_default();
            if is_in && !jid_str.is_empty() {
                found.insert(phone, jid_str.clone());
                if let Some(lid_val) = user.get_child("lid").and_then(|l| l.attr_string("val")) {
                    let pn_user = jid_str.split('@').next().unwrap_or("");
                    let lid_user = lid_val
                        .split('@')
                        .next()
                        .unwrap_or(&lid_val)
                        .split(':')
                        .next()
                        .unwrap_or("");
                    if !pn_user.is_empty() && !lid_user.is_empty() {
                        let _ = client.store().save_lid_mapping(pn_user, lid_user);
                    }
                }
            }
        }
    }
    Ok(normalized_queries
        .into_iter()
        .map(|(query, forms)| {
            let hit = forms.iter().find_map(|f| found.get(f).cloned());
            CheckedNumber {
                query,
                exists: hit.is_some(),
                jid: hit,
            }
        })
        .collect())
}

/// Atualiza participantes de um grupo via IQ `w:g2`: `action` deve ser
/// `"add"`, `"remove"`, `"promote"` ou `"demote"`.
pub async fn group_update_participants(
    client: &Client,
    group: &Jid,
    participants: &[Jid],
    action: &str,
) -> Result<Vec<(String, String)>> {
    if !matches!(action, "add" | "remove" | "promote" | "demote") {
        return Err(ClientError::Internal(format!(
            "ação de grupo inválida: {action}"
        )));
    }
    let children: Vec<Node> = participants
        .iter()
        .map(|p| Node::new("participant").attr("jid", NodeValue::Jid(p.to_non_ad())))
        .collect();
    let resp = client
        .send_iq(
            "w:g2",
            "set",
            &group.to_non_ad(),
            vec![Node::new(action).children(children)],
        )
        .await?;
    let mut results = Vec::new();
    if let Some(act_node) = resp.get_child(action) {
        for p in act_node.child_nodes() {
            if p.tag == "participant" {
                let jid = p.attr_string("jid").unwrap_or_default();
                let status = p
                    .attr_string("error")
                    .or_else(|| p.attr_string("type"))
                    .unwrap_or_else(|| "ok".into());
                results.push((jid, status));
            }
        }
    }
    Ok(results)
}

/// Obtém o código de convite atual do grupo (`https://chat.whatsapp.com/<code>`).
pub async fn group_invite_code(client: &Client, group: &Jid) -> Result<String> {
    let resp = client
        .send_iq("w:g2", "get", &group.to_non_ad(), vec![Node::new("invite")])
        .await?;
    resp.get_child("invite")
        .and_then(|n| n.attr_string("code"))
        .ok_or_else(|| ClientError::Internal("resposta sem código de convite".into()))
}

/// Revoga o link de convite do grupo e retorna o novo código.
pub async fn group_revoke_invite(client: &Client, group: &Jid) -> Result<String> {
    let resp = client
        .send_iq("w:g2", "set", &group.to_non_ad(), vec![Node::new("invite")])
        .await?;
    resp.get_child("invite")
        .and_then(|n| n.attr_string("code"))
        .ok_or_else(|| ClientError::Internal("resposta sem novo código de convite".into()))
}

/// Sai de um grupo via IQ `w:g2` `<leave>`.
pub async fn group_leave(client: &Client, group: &Jid) -> Result<()> {
    let server = Jid::new("", "g.us");
    let leave = Node::new("leave").children(vec![
        Node::new("group").attr("id", NodeValue::Jid(group.to_non_ad()))
    ]);
    let _ = client.send_iq("w:g2", "set", &server, vec![leave]).await?;
    Ok(())
}

/// Atualiza a descrição de um grupo via IQ `w:g2` `<description>`.
pub async fn group_set_description(client: &Client, group: &Jid, description: &str) -> Result<()> {
    let trimmed = description.trim();
    let desc_node = if trimmed.is_empty() {
        Node::new("description").attr("delete", "true")
    } else {
        Node::new("description")
            .attr("id", client.next_request_id())
            .children(vec![Node::new("body").bytes(trimmed.as_bytes().to_vec())])
    };
    let _ = client
        .send_iq("w:g2", "set", &group.to_non_ad(), vec![desc_node])
        .await?;
    Ok(())
}

/// Envia mensagem de protocolo para nossos próprios aparelhos.
///
/// (`category="peer"`) — usada para pedir chaves de appstate ao telefone.
/// Segue o formato do whatsmeow: meta appdata + fanout cifrado.
/// Cria um grupo — whatsmeow `CreateGroup`. Retorna o JID do grupo criado.
pub async fn create_group(client: &Client, subject: &str, participants: &[Jid]) -> Result<String> {
    let server = Jid::new("", "g.us");
    let mut children = vec![Node::new("member_add_mode").bytes(b"all_member".to_vec())];
    for p in participants {
        let bare = p.to_non_ad();
        let mut node = Node::new("participant").attr("jid", NodeValue::Jid(bare.clone()));
        // participantes LID precisam do phone_number paralelo
        if bare.is_lid() {
            if let Ok(Some(pn)) = client.store().pn_for_lid(&bare.user) {
                if let Ok(pn_jid) = format!("{pn}@s.whatsapp.net").parse::<Jid>() {
                    node = node.attr("phone_number", NodeValue::Jid(pn_jid));
                }
            }
        }
        children.push(node);
    }
    let content = Node::new("create")
        .attr("subject", subject)
        .children(children);
    let resp = client
        .send_iq("w:g2", "set", &server, vec![content])
        .await?;
    tracing::debug!("create group resposta: {resp:?}");
    let group = resp
        .get_child("group")
        .ok_or_else(|| ClientError::Internal(format!("resposta sem group: {resp:?}")))?;
    // o identificador vem no attr id como número puro — o jid é <id>@g.us
    if let Some(jid) = group.attr_jid("jid") {
        return Ok(jid.to_string());
    }
    if let Some(id) = group.attr_string("id") {
        if let Ok(jid) = format!("{id}@g.us").parse::<Jid>() {
            return Ok(jid.to_string());
        }
    }
    Err(ClientError::Internal("group sem identificador".into()))
}

pub async fn send_peer_message(
    client: &Client,
    message: &wa::Message,
    high_priority: bool,
) -> Result<String> {
    send_peer_message_attrs(client, message, high_priority, false).await
}

/// Variante com controle do `push_priority`: `high_force` acorda o telefone
/// mesmo em doze profundo (android mata o processo de push normal) e leva
/// `privacy_sensitive` — whatsmeow usa exatamente isso para history sync
/// sob demanda, send.go:~1067.
pub async fn send_peer_message_attrs(
    client: &Client,
    message: &wa::Message,
    high_priority: bool,
    high_force: bool,
) -> Result<String> {
    let own = client.device();
    let own_jid_str = own.jid.clone().ok_or(ClientError::NotPaired)?;
    let own_jid: Jid = own_jid_str
        .parse()
        .map_err(|_| ClientError::Internal("jid próprio inválido".into()))?;
    let own_lid_jid: Option<Jid> = own.lid.as_deref().and_then(|l| l.parse().ok());
    let id = generate_message_id(client);
    let plaintext = message.encode_to_vec();
    // fanout para todos os nossos dispositivos — formato que já provou
    // chegar ao telefone e voltar com keyshare. a estrutura flat do
    // whatsmeow (enc solto para device 0) não foi respondida na prática.
    let mut devices = get_user_devices(client, &[own_jid.to_non_ad()]).await?;
    devices.sort();
    devices.dedup();
    let (participant_nodes, any_pkmsg) = encrypt_fanout(
        client,
        &devices,
        &plaintext,
        None,
        &own_jid,
        own_lid_jid.as_ref(),
        &[],
    )
    .await?;
    let mut node = Node::new("message")
        .attr("id", id.clone())
        .attr("type", "text")
        .attr("category", "peer")
        .attr("to", NodeValue::Jid(own_jid.to_non_ad()));
    if high_force {
        node = node
            .attr("push_priority", "high_force")
            .attr("privacy_sensitive", "1");
    } else if high_priority {
        node = node.attr("push_priority", "high");
    }
    let mut children = vec![
        Node::new("meta").attr("appdata", "default"),
        Node::new("participants").children(participant_nodes),
    ];
    if any_pkmsg {
        children.extend(device_identity_node(client));
    }
    node = node.children(children);
    client.send_node(&node).await?;
    Ok(id)
}

/// Apaga uma mensagem para todos (revogação). `target_sender` é quem
/// enviou a original — nós mesmos ou outro participante (admins de grupo).
pub async fn send_revoke(
    client: &Client,
    chat: &Jid,
    target_msg_id: &str,
    from_me: bool,
) -> Result<String> {
    let message = wa::Message {
        protocol_message: Some(Box::new(wa::message::ProtocolMessage {
            r#type: Some(0), // REVOKE
            key: Some(wa::MessageKey {
                remote_jid: Some(chat.to_string()),
                id: Some(target_msg_id.into()),
                from_me: Some(from_me),
                participant: None,
            }),
            ..Default::default()
        })),
        ..Default::default()
    };
    let edit_attr = if from_me { "7" } else { "8" };
    let id = send_message_attrs(client, chat, &message, &[("edit", edit_attr)]).await?;
    // cópia DSM não volta ao device emissor — a revogação precisa
    // aparecer na hora na nossa própria UI
    if from_me {
        let _ = client.store().message_delete(target_msg_id);
        client.emit(Event::MessageRevoked {
            chat: canonical_chat_jid(client, chat),
            msg_id: target_msg_id.into(),
        });
    }
    Ok(id)
}

/// Edita o texto de uma mensagem enviada.
pub async fn send_edit(
    client: &Client,
    chat: &Jid,
    target_msg_id: &str,
    new_text: &str,
) -> Result<String> {
    let edited = wa::Message {
        conversation: Some(new_text.into()),
        ..Default::default()
    };
    // o protocolo embrulha edições em edited_message (FutureProofMessage)
    // no nível superior — sem o wrapper o telefone ignora mesmo com ack
    let inner = wa::Message {
        protocol_message: Some(Box::new(wa::message::ProtocolMessage {
            r#type: Some(14), // MESSAGE_EDIT
            key: Some(wa::MessageKey {
                remote_jid: Some(chat.to_string()),
                id: Some(target_msg_id.into()),
                from_me: Some(true),
                participant: None,
            }),
            edited_message: Some(Box::new(edited)),
            timestamp_ms: Some(
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| d.as_millis() as i64),
            ),
            ..Default::default()
        })),
        ..Default::default()
    };
    let message = wa::Message {
        edited_message: Some(Box::new(wa::message::FutureProofMessage {
            message: Some(Box::new(inner)),
        })),
        ..Default::default()
    };
    let id = send_message_attrs(client, chat, &message, &[("edit", "1")]).await?;
    // cópia DSM não volta ao device emissor — reflete a edição na hora
    let _ = client.store().message_edit_body(target_msg_id, new_text);
    client.emit(Event::MessageEdited {
        chat: canonical_chat_jid(client, chat),
        msg_id: target_msg_id.into(),
        new_body: new_text.into(),
    });
    Ok(id)
}

/// Extrai os dígitos do telefone (`waid=` ou linha `TEL`) de um vCard 3.0.
pub(crate) fn extract_vcard_phone(vcard: &str) -> Option<String> {
    for line in vcard.lines() {
        let trimmed = line.trim();
        let upper = trimmed.to_ascii_uppercase();
        if let Some(pos) = upper.find("WAID=") {
            let rest = &trimmed[pos + 5..];
            let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
            if digits.len() >= 6 {
                return Some(digits);
            }
        }
        if upper.starts_with("TEL") {
            if let Some((_, val)) = trimmed.split_once(':') {
                let digits: String = val.chars().filter(char::is_ascii_digit).collect();
                if digits.len() >= 6 {
                    return Some(digits);
                }
            }
        }
    }
    None
}

/// Compartilha um cartão de contato (vCard 3.0) em uma conversa.
pub async fn send_contact(
    client: &Client,
    chat: &Jid,
    display_name: &str,
    phone: &str,
) -> Result<String> {
    let name = display_name.trim();
    let digits: String = phone.chars().filter(char::is_ascii_digit).collect();
    let vcard = if digits.is_empty() {
        format!("BEGIN:VCARD\nVERSION:3.0\nN:;{name};;;\nFN:{name}\nEND:VCARD")
    } else {
        format!(
            "BEGIN:VCARD\nVERSION:3.0\nN:;{name};;;\nFN:{name}\nTEL;type=CELL;type=VOICE;waid={digits}:+{digits}\nEND:VCARD"
        )
    };
    let message = wa::Message {
        contact_message: Some(Box::new(wa::message::ContactMessage {
            display_name: Some(name.into()),
            vcard: Some(vcard),
            ..Default::default()
        })),
        ..Default::default()
    };
    send_message(client, chat, &message).await
}
