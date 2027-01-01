//! Gestão de prekeys: upload após login/pareamento e fetch para novos contatos.

use rz_binary::{Jid, Node, NodeValue};

use crate::error::{ClientError, Result};
use crate::Client;

/// Quantas prekeys o servidor deve ter sempre; abaixo disso fazemos upload.
pub const MIN_PREKEY_COUNT: u32 = 5;
/// Lote inicial grande após o pareamento.
pub const INITIAL_UPLOAD_COUNT: u32 = 812;
/// Lote de reposição normal.
pub const NORMAL_UPLOAD_COUNT: u32 = 50;

fn prekey_node(id: u32, key: &rz_signal::KeyPair) -> Node {
    Node::new("key").children(vec![
        Node::new("id").bytes(id.to_be_bytes()[1..].to_vec()),
        Node::new("value").bytes(key.public.to_vec()),
    ])
}

/// Consulta quantas prekeys o servidor tem para nós.
pub async fn server_prekey_count(client: &Client) -> Result<u32> {
    let server = Jid::new("", rz_binary::SERVER_USER);
    let resp = client
        .send_iq("encrypt", "get", &server, vec![Node::new("count")])
        .await?;
    let count = resp
        .get_child("count")
        .and_then(|c| c.attr_string("value"))
        .and_then(|v| v.parse::<u32>().ok())
        .unwrap_or(0);
    Ok(count)
}

/// Garante prekeys suficientes no servidor: mede, gera e envia se preciso.
pub async fn ensure_prekeys_uploaded(client: &Client) -> Result<()> {
    let store = client.store();
    let server_count = server_prekey_count(client).await.unwrap_or(0);
    let db_count = store.unuploaded_prekey_count()?;
    if server_count >= MIN_PREKEY_COUNT && db_count == 0 {
        return Ok(());
    }
    let initial = server_count == 0 && store.last_prekey_id()? == 0;
    let wanted = if initial {
        INITIAL_UPLOAD_COUNT
    } else {
        NORMAL_UPLOAD_COUNT
    };
    upload_prekeys(client, wanted).await
}

/// Gera `count` prekeys novas e envia o pacote de upload.
pub async fn upload_prekeys(client: &Client, count: u32) -> Result<()> {
    let store = client.store();
    let device = client.device();
    let start_id = store.last_prekey_id()? + 1;

    let mut key_nodes = Vec::with_capacity(count as usize);
    for i in 0..count {
        let id = start_id + i;
        let key = rz_signal::KeyPair::generate();
        store.store_prekey(id, &key, false)?;
        key_nodes.push(prekey_node(id, &key));
    }

    let content = vec![
        Node::new("registration").bytes(device.registration_id.to_be_bytes().to_vec()),
        Node::new("type").bytes(vec![5u8]),
        Node::new("identity").bytes(device.identity.public.to_vec()),
        Node::new("list").children(key_nodes),
        Node::new("skey").children(vec![
            Node::new("id").bytes(device.signed_pre_key_id.to_be_bytes()[1..].to_vec()),
            Node::new("value").bytes(device.signed_pre_key.public.to_vec()),
            Node::new("signature").bytes(device.signed_pre_key_signature.to_vec()),
        ]),
    ];
    let server = Jid::new("", rz_binary::SERVER_USER);
    client.send_iq("encrypt", "set", &server, content).await?;
    store.mark_prekeys_uploaded()?;
    Ok(())
}

/// Bundle de prekey de um contato, decodificado da resposta do servidor.
#[derive(Clone, Debug)]
pub struct PreKeyBundle {
    pub registration_id: u32,
    pub device_id: u32,
    pub pre_key: Option<(u32, [u8; 32])>,
    pub signed_pre_key_id: u32,
    pub signed_pre_key: [u8; 32],
    pub signed_pre_key_signature: [u8; 64],
    pub identity: [u8; 32],
}

/// Busca bundles de prekey para os JIDs dados (um por dispositivo).
pub async fn fetch_prekeys(client: &Client, jids: &[Jid]) -> Result<Vec<(Jid, PreKeyBundle)>> {
    if jids.is_empty() {
        return Ok(Vec::new());
    }
    let users: Vec<Node> = jids
        .iter()
        .map(|j| {
            Node::new("user")
                .attr("jid", NodeValue::Jid(j.clone()))
                .attr("reason", "identity")
        })
        .collect();
    let server = Jid::new("", rz_binary::SERVER_USER);
    let resp = client
        .send_iq(
            "encrypt",
            "get",
            &server,
            vec![Node::new("key").children(users)],
        )
        .await?;
    tracing::debug!("fetch_prekeys resposta completa: {resp:?}");
    let mut out = Vec::new();
    let list = resp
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
        let Ok(jid) = jid_str.parse::<Jid>() else {
            continue;
        };
        match parse_bundle(user) {
            Ok(bundle) => out.push((jid, bundle)),
            Err(e) => tracing::warn!("bundle inválido de {jid}: {e}"),
        }
    }
    Ok(out)
}

fn bytes32(node: Option<&Node>) -> Result<[u8; 32]> {
    let b = node
        .and_then(|n| n.content_bytes())
        .ok_or_else(|| ClientError::Internal("faltam bytes no bundle".into()))?;
    b.try_into()
        .map_err(|_| ClientError::Internal("bytes com tamanho errado no bundle".into()))
}

fn parse_key_node(node: &Node) -> Result<(u32, [u8; 32])> {
    let id_bytes = node
        .get_child("id")
        .and_then(|c| c.content_bytes())
        .ok_or_else(|| ClientError::Internal("sem id no prekey".into()))?;
    let mut padded = [0u8; 4];
    let start = 4usize.saturating_sub(id_bytes.len());
    padded[start..].copy_from_slice(&id_bytes[..id_bytes.len().min(4)]);
    let id = u32::from_be_bytes(padded);
    let value = bytes32(node.get_child("value"))?;
    Ok((id, value))
}

fn parse_bundle(user: &Node) -> Result<PreKeyBundle> {
    let registration_bytes = user
        .get_child("registration")
        .and_then(|c| c.content_bytes())
        .ok_or_else(|| ClientError::Internal("sem registration".into()))?;
    if registration_bytes.len() != 4 {
        return Err(ClientError::Internal("registration malformada".into()));
    }
    #[allow(clippy::expect_used)]
    let registration_id = u32::from_be_bytes(registration_bytes.try_into().expect("4 bytes"));

    // alguns servidores aninham dentro de <keys>
    let keys_node = user.get_child("keys").unwrap_or(user);
    let identity = bytes32(keys_node.get_child("identity"))?;
    let skey = keys_node
        .get_child("skey")
        .ok_or_else(|| ClientError::Internal("sem skey".into()))?;
    let (signed_pre_key_id, signed_pre_key) = parse_key_node(skey)?;
    let signature: [u8; 64] = skey
        .get_child("signature")
        .and_then(|c| c.content_bytes())
        .and_then(|b| <[u8; 64]>::try_from(b).ok())
        .ok_or_else(|| ClientError::Internal("assinatura do skey inválida".into()))?;
    let pre_key = keys_node
        .get_child("key")
        .and_then(|k| parse_key_node(k).ok());

    let device_id = user
        .attr_jid("jid")
        .map(|j| u32::from(j.device))
        .unwrap_or(0);

    Ok(PreKeyBundle {
        registration_id,
        device_id,
        pre_key,
        signed_pre_key_id,
        signed_pre_key,
        signed_pre_key_signature: signature,
        identity,
    })
}
