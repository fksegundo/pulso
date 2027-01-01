//! Appstate sync: estado cifrado do servidor com contatos, pins, mutes,
//! arquivamentos e configurações. O telefone compartilha as chaves via
//! protocol message após o pareamento; cada mutação é AES-CBC + HMAC.
//!
//! Divergência consciente do whatsmeow: não validamos o LT-Hash de 128
//! bytes do snapshot (a cadeia de integridade global). As mutações em si
//! são validadas por HMAC — o que pulamos é só a verificação agregada.

use aes::cipher::{block_padding::Pkcs7, BlockModeDecrypt, KeyIvInit};
use prost::Message as _;
use rz_binary::Node;
use rz_proto::whatsapp as wa;

use crate::error::{ClientError, Result};
use crate::{Client, Event};

type Aes256CbcDec = cbc::Decryptor<aes::Aes256>;

pub const PATCH_CRITICAL_UNBLOCK_LOW: &str = "critical_unblock_low";
pub const PATCH_REGULAR_HIGH: &str = "regular_high";
pub const PATCH_REGULAR: &str = "regular";
pub const PATCH_REGULAR_LOW: &str = "regular_low";

/// Chaves expandidas de uma appstate key: HKDF-256 sem salt,
/// info "WhatsApp Mutation Keys", 160 bytes em 5 fatias.
struct ExpandedKeys {
    index: [u8; 32],
    value_encryption: [u8; 32],
    value_mac: [u8; 32],
    #[allow(dead_code)]
    snapshot_mac: [u8; 32],
    #[allow(dead_code)]
    patch_mac: [u8; 32],
}

fn expand_keys(key_data: &[u8]) -> ExpandedKeys {
    let mut out = [0u8; 160];
    #[allow(clippy::expect_used)]
    rz_signal::crypto::hkdf_sha256_zero_salt(key_data, b"WhatsApp Mutation Keys", &mut out)
        .expect("hkdf 160 bytes");
    let mut k = ExpandedKeys {
        index: [0; 32],
        value_encryption: [0; 32],
        value_mac: [0; 32],
        snapshot_mac: [0; 32],
        patch_mac: [0; 32],
    };
    k.index.copy_from_slice(&out[0..32]);
    k.value_encryption.copy_from_slice(&out[32..64]);
    k.value_mac.copy_from_slice(&out[64..96]);
    k.snapshot_mac.copy_from_slice(&out[96..128]);
    k.patch_mac.copy_from_slice(&out[128..160]);
    k
}

fn hmac_sha256(key: &[u8], parts: &[&[u8]]) -> [u8; 32] {
    rz_signal::crypto::hmac_sha256(key, parts)
}

fn hmac_sha512(key: &[u8], parts: &[&[u8]]) -> [u8; 64] {
    use hmac::{Hmac, Mac};
    use sha2::Sha512;
    #[allow(clippy::expect_used)]
    let mut mac = <Hmac<Sha512> as Mac>::new_from_slice(key).expect("hmac key");
    for part in parts {
        mac.update(part);
    }
    let out = mac.finalize().into_bytes();
    let mut r = [0u8; 64];
    r.copy_from_slice(&out);
    r
}

/// MAC do conteúdo da mutação: HMAC-SHA512 truncado sobre
/// operação+1 | keyID | dados | tamanho(keyID)+1 em 8 bytes big-endian.
fn generate_content_mac(
    #[allow(dead_code)] operation_set: bool,
    data: &[u8],
    key_id: &[u8],
    key: &[u8; 32],
) -> [u8; 32] {
    // whatsmeow: byte(operation)+1 com SET=0 REMOVE=1 → SET vira 1, REMOVE vira 2
    let op_byte = [if operation_set { 1u8 } else { 2u8 }];
    let len_bytes = ((key_id.len() + 1) as u64).to_be_bytes();
    let full = hmac_sha512(key, &[&op_byte, key_id, data, &len_bytes]);
    let mut out = [0u8; 32];
    out.copy_from_slice(&full[..32]);
    out
}

struct DecodedMutation {
    index: Vec<String>,
    value: wa::SyncActionValue,
    #[allow(dead_code)]
    operation_set: bool,
}

fn decode_mutation(
    client: &Client,
    mutation: &wa::SyncdMutation,
) -> Result<Option<DecodedMutation>> {
    let record = mutation
        .record
        .as_ref()
        .ok_or_else(|| ClientError::Internal("mutation sem record".into()))?;
    let key_id = record
        .key_id
        .as_ref()
        .and_then(|k| k.id.clone())
        .unwrap_or_default();
    let key_data = client.store().appstate_key(&key_id)?.ok_or_else(|| {
        ClientError::Internal(format!(
            "appstate key {:02x?} ausente",
            &key_id[..key_id.len().min(4)]
        ))
    })?;
    let keys = expand_keys(&key_data);

    let blob = record
        .value
        .as_ref()
        .and_then(|v| v.blob.clone())
        .unwrap_or_default();
    if blob.len() < 32 + 16 {
        return Err(ClientError::Internal("blob de mutation curto".into()));
    }
    let (content, value_mac) = blob.split_at(blob.len() - 32);
    let operation_set = mutation.operation.unwrap_or(0) == 0;

    let expected = generate_content_mac(operation_set, content, &key_id, &keys.value_mac);
    if !bool::from(subtle::ConstantTimeEq::ct_eq(&expected[..], value_mac)) {
        return Err(ClientError::Internal("value MAC não confere".into()));
    }

    let (iv, ciphertext) = content.split_at(16);
    let mut buf = ciphertext.to_vec();
    let plaintext = Aes256CbcDec::new_from_slices(&keys.value_encryption, iv)
        .map_err(|_| ClientError::Internal("mutation aes key/iv".into()))?
        .decrypt_padded::<Pkcs7>(&mut buf)
        .map_err(|_| ClientError::Internal("mutation aes padding".into()))?
        .to_vec();

    let action_data =
        wa::SyncActionData::decode(plaintext.as_slice()).map_err(|_| ClientError::ProtoDecode)?;

    // index MAC: HMAC-SHA256(index_key, index bytes)
    if let Some(index_bytes) = &action_data.index {
        if let Some(index_mac) = record.index.as_ref().and_then(|i| i.blob.clone()) {
            let expected_index = hmac_sha256(&keys.index, &[index_bytes]);
            if !bool::from(subtle::ConstantTimeEq::ct_eq(
                &expected_index[..],
                &index_mac[..],
            )) {
                return Err(ClientError::Internal("index MAC não confere".into()));
            }
        }
    }

    let index: Vec<String> = action_data
        .index
        .as_ref()
        .and_then(|b| serde_json::from_slice::<Vec<String>>(b).ok())
        .unwrap_or_default();
    let value = action_data
        .value
        .ok_or_else(|| ClientError::Internal("mutation sem value".into()))?;
    Ok(Some(DecodedMutation {
        index,
        value,
        operation_set,
    }))
}

/// Baixa e aplica patches de uma coleção. Retorna quantas mutações aplicou.
pub async fn fetch_appstate(client: &Client, name: &str, full_sync: bool) -> Result<usize> {
    let mut total = 0usize;
    let mut version = if full_sync {
        0u64
    } else {
        appstate_version(client, name)
    };
    let mut want_snapshot = version == 0;
    let mut has_more = true;
    let server = rz_binary::Jid::new("", rz_binary::SERVER_USER);

    while has_more {
        let mut collection = Node::new("collection").attr("name", name).attr(
            "return_snapshot",
            if want_snapshot { "true" } else { "false" },
        );
        if !want_snapshot {
            collection = collection.attr("version", version.to_string());
        }
        let sync = Node::new("sync").children(vec![collection]);
        let resp = client
            .send_iq("w:sync:app:state", "set", &server, vec![sync])
            .await?;

        let collections = find_collections(&resp);
        let mut found = false;
        for coll in collections {
            if coll.attr_string("name").as_deref() != Some(name) {
                continue;
            }
            found = true;
            has_more = coll
                .attr_string("has_more_patches")
                .map(|v| v == "true")
                .unwrap_or(false);

            // snapshot completo (primeira sync)
            if let Some(snapshot_node) = coll.get_child("snapshot") {
                if let Some(bytes) = snapshot_node.content_bytes() {
                    let (n, v) = apply_snapshot(client, bytes).await?;
                    total += n;
                    if v > 0 {
                        set_appstate_version(client, name, v);
                    }
                }
            }
            // patches incrementais
            if let Some(patches_node) = coll.get_child("patches") {
                for patch_node in patches_node.child_nodes() {
                    if patch_node.tag != "patch" {
                        continue;
                    }
                    if let Some(bytes) = patch_node.content_bytes() {
                        let (n, v) = apply_patch(client, bytes).await?;
                        total += n;
                        if v > 0 {
                            set_appstate_version(client, name, v);
                        }
                    }
                }
            }
            want_snapshot = false;
        }
        if !found {
            has_more = false;
        }
        // version sobe para a do último patch aplicado — lida dentro dos applies
        version = appstate_version(client, name);
    }
    Ok(total)
}

fn find_collections(node: &Node) -> Vec<&Node> {
    let mut out = Vec::new();
    fn scan<'a>(node: &'a Node, out: &mut Vec<&'a Node>) {
        if node.tag == "collection" {
            out.push(node);
        }
        for child in node.child_nodes() {
            scan(child, out);
        }
    }
    scan(node, &mut out);
    out
}

fn appstate_version(client: &Client, name: &str) -> u64 {
    client
        .store()
        .kv_get(&format!("appstate_version:{name}"))
        .ok()
        .flatten()
        .and_then(|b| String::from_utf8(b).ok())
        .and_then(|s| s.parse().ok())
        .unwrap_or(0)
}

fn set_appstate_version(client: &Client, name: &str, version: u64) {
    let _ = client.store().kv_set(
        &format!("appstate_version:{name}"),
        version.to_string().as_bytes(),
    );
}

async fn apply_snapshot(client: &Client, blob_ref_bytes: &[u8]) -> Result<(usize, u64)> {
    // o snapshot vem como ExternalBlobReference — download cifrado do blob
    let blob_ref =
        wa::ExternalBlobReference::decode(blob_ref_bytes).map_err(|_| ClientError::ProtoDecode)?;
    let data = crate::media::download_media(
        client,
        blob_ref.direct_path.as_deref().unwrap_or(""),
        crate::media::MediaType::History,
        blob_ref.media_key.as_deref().unwrap_or(&[]),
        blob_ref.file_enc_sha256.as_deref().unwrap_or(&[]),
        blob_ref.file_sha256.as_deref().unwrap_or(&[]),
    )
    .await?;
    let snapshot =
        wa::SyncdSnapshot::decode(data.as_slice()).map_err(|_| ClientError::ProtoDecode)?;
    let scan: Vec<wa::SyncdMutation> = snapshot
        .records
        .iter()
        .map(|r| wa::SyncdMutation {
            operation: Some(0),
            record: Some(r.clone()),
        })
        .collect();
    request_missing_keys(client, &scan);
    let mut applied = 0;
    let mut failures = 0;
    for record in &snapshot.records {
        let mutation = wa::SyncdMutation {
            operation: Some(0), // snapshot é sempre SET
            record: Some(record.clone()),
        };
        match decode_mutation(client, &mutation) {
            Ok(Some(decoded)) => {
                apply_action(client, &decoded);
                applied += 1;
            }
            Ok(None) => {}
            Err(e) => {
                failures += 1;
                tracing::debug!("mutation de snapshot ignorada: {e}");
            }
        }
    }
    if failures > 0 {
        return Err(ClientError::Internal(format!(
            "snapshot com {failures} mutações não decifradas — aguardando chaves"
        )));
    }
    let version = snapshot.version.and_then(|v| v.version).unwrap_or(0);
    Ok((applied, version))
}

/// Varre as mutações atrás de key_ids que não temos e pede ao telefone.
fn request_missing_keys(client: &Client, mutations: &[wa::SyncdMutation]) {
    let mut missing: Vec<Vec<u8>> = Vec::new();
    for mutation in mutations {
        if let Some(record) = &mutation.record {
            if let Some(key_id) = record.key_id.as_ref().and_then(|k| k.id.clone()) {
                if key_id.is_empty() || missing.contains(&key_id) {
                    continue;
                }
                if matches!(client.store().appstate_key(&key_id), Ok(None)) {
                    missing.push(key_id);
                }
            }
        }
    }
    if !missing.is_empty() {
        tracing::info!(
            "appstate: pedindo {} chaves ausentes ao telefone",
            missing.len()
        );
        let client = client.clone();
        tokio::spawn(async move {
            if let Err(e) = request_appstate_keys(&client, &missing).await {
                tracing::debug!("falha ao pedir chaves de appstate: {e}");
            }
        });
    }
}

async fn apply_patch(client: &Client, patch_bytes: &[u8]) -> Result<(usize, u64)> {
    let patch = wa::SyncdPatch::decode(patch_bytes).map_err(|_| ClientError::ProtoDecode)?;
    request_missing_keys(client, &patch.mutations);
    let mut applied = 0;
    let mut failures = 0;
    for mutation in &patch.mutations {
        match decode_mutation(client, mutation) {
            Ok(Some(decoded)) => {
                apply_action(client, &decoded);
                applied += 1;
            }
            Ok(None) => {}
            Err(e) => {
                failures += 1;
                tracing::debug!("mutation ignorada: {e}");
            }
        }
    }
    // mutation que não decifra é quase sempre chave ausente — se avançarmos
    // a versão mesmo assim, ela se perde para sempre. falha o patch inteiro:
    // o sync para aqui e recomeça quando as chaves chegarem.
    if failures > 0 {
        return Err(ClientError::Internal(format!(
            "{failures} mutações não decifraram — sync pausado até as chaves chegarem"
        )));
    }
    let version = patch.version.and_then(|v| v.version).unwrap_or(0);
    Ok((applied, version))
}

/// Despacha uma mutação decifrada para o estado local.
fn apply_action(client: &Client, mutation: &DecodedMutation) {
    let Some(kind) = mutation.index.first().cloned() else {
        return;
    };
    let jid_arg = mutation.index.get(1).cloned().unwrap_or_default();
    let store = client.store();
    // salt NCT: base do cstoken anti-spam que o servidor exige em DMs de
    // não-contatos — sem ele as mensagens somem silenciosamente no servidor
    if kind == "nct_salt_sync" {
        if let Some(salt) = mutation
            .value
            .nct_salt_sync_action
            .as_ref()
            .and_then(|a| a.salt.clone())
        {
            tracing::info!("appstate: NCT salt capturado ({} bytes)", salt.len());
            let _ = store.kv_set("nct_salt", &salt);
        }
        return;
    }
    match kind.as_str() {
        "contact" => {
            if let Some(contact) = &mutation.value.contact_action {
                let name = contact
                    .full_name
                    .clone()
                    .or_else(|| contact.first_name.clone())
                    .unwrap_or_default();
                if !name.is_empty() {
                    let user = jid_arg.split('@').next().unwrap_or(&jid_arg);
                    let _ = store.save_pushname(user, &name);
                    let _ = store.upsert_chat(&jid_arg, Some(&name), 0);
                }
                // pares PN/LID do contato — o nome vale para os dois
                // endereços, porque remetentes chegam como LID nas mensagens
                if let (Some(pn), Some(lid)) = (&contact.pn_jid, &contact.lid_jid) {
                    let pn_user = pn.split('@').next().unwrap_or(pn);
                    let lid_user = lid.split('@').next().unwrap_or(lid);
                    let _ = store.save_lid_mapping(pn_user, lid_user);
                    if let Some(contact2) = &mutation.value.contact_action {
                        if let Some(name) = contact2
                            .full_name
                            .clone()
                            .or_else(|| contact2.first_name.clone())
                        {
                            if !name.is_empty() {
                                let _ = store.save_pushname(pn_user, &name);
                                let _ = store.save_pushname(lid_user, &name);
                                let _ =
                                    store.upsert_chat(&format!("{lid_user}@lid"), Some(&name), 0);
                            }
                        }
                    }
                }
            }
        }
        "mute" => {
            if let Some(mute) = &mutation.value.mute_action {
                let until = if mute.mute_end_timestamp.unwrap_or(0) > 0 {
                    mute.mute_end_timestamp.unwrap_or(0) / 1000
                } else if mute.muted.unwrap_or(false) {
                    -1 // mudo indefinido
                } else {
                    0
                };
                let _ = store.chat_set_mute(&jid_arg, until);
            }
        }
        "archive" => {
            if let Some(archive) = &mutation.value.archive_chat_action {
                let _ = store.chat_set_archived(&jid_arg, archive.archived.unwrap_or(false));
            }
        }
        "pin_v1" => {
            if let Some(pin) = &mutation.value.pin_action {
                let _ = store.chat_set_pinned(&jid_arg, pin.pinned.unwrap_or(false));
            }
        }
        "markChatAsRead" => {
            if let Some(mark) = &mutation.value.mark_chat_as_read_action {
                if mark.read.unwrap_or(false) {
                    let _ = store.chat_set_unread(&jid_arg, 0);
                }
            }
        }
        "deleteChat" | "clearChat" => {
            // não implementado: apagar histórico local por sincronização é
            // destrutivo demais para rodar sem confirmação do usuário
            tracing::info!("appstate pediu {} em {} — ignorado", kind, jid_arg);
        }
        _ => {
            tracing::trace!("appstate action não tratada: {kind}");
        }
    }
}

/// Pede as chaves de appstate aos nossos outros aparelhos. O telefone
/// responde com um app_state_sync_key_share.
pub async fn request_appstate_keys(client: &Client, key_ids: &[Vec<u8>]) -> Result<()> {
    let keys: Vec<wa::message::AppStateSyncKeyId> = key_ids
        .iter()
        .map(|id| wa::message::AppStateSyncKeyId {
            key_id: Some(id.clone()),
        })
        .collect();
    let message = wa::Message {
        protocol_message: Some(Box::new(wa::message::ProtocolMessage {
            r#type: Some(7), // AppStateSyncKeyRequest
            app_state_sync_key_request: Some(wa::message::AppStateSyncKeyRequest { key_ids: keys }),
            ..Default::default()
        })),
        ..Default::default()
    };
    crate::message::send_peer_message(client, &message, true)
        .await
        .map(|_| ())
}

/// Sync inicial após login: coleções essenciais. Falhas aqui não derrubam
/// o cliente — o app funciona sem nomes, só fica mais feio.
/// Roda uma passada de sync. Retorna true quando todas as coleções
/// fecharam sem pendências — false significa que vale tentar de novo.
pub async fn initial_sync(client: &Client) -> bool {
    // cada fetch re-pede as chaves ausentes automaticamente, então uma
    // única passada basta por tentativa — nada de espera interna
    let mut failures = 0;
    for name in [
        PATCH_CRITICAL_UNBLOCK_LOW,
        PATCH_REGULAR_HIGH,
        PATCH_REGULAR,
        PATCH_REGULAR_LOW,
    ] {
        match fetch_appstate(client, name, false).await {
            Ok(n) if n > 0 => tracing::info!("appstate {name}: {n} mutações aplicadas"),
            Ok(_) => tracing::debug!("appstate {name}: nada novo"),
            Err(e) => {
                failures += 1;
                tracing::debug!("appstate {name} falhou (tolerado): {e}");
            }
        }
    }
    if failures == 0 {
        client.emit(Event::AppStateSynced);
    }
    failures == 0
}
