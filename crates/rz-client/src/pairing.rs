//! Pareamento: montagem do QR, validação HMAC/assinaturas e confirmação.

use base64::Engine;
use hmac::{Hmac, Mac};
use prost::Message;
use rz_binary::{Jid, Node, NodeValue};
use rz_proto::whatsapp as wa;
use sha2::Sha256;

use crate::error::{ClientError, Result};
use crate::{Client, Event, Shared};
use std::sync::Arc;

type HmacSha256 = Hmac<Sha256>;

const ADV_ACCOUNT_SIGNATURE_PREFIX: &[u8] = &[6, 0];
const ADV_DEVICE_SIGNATURE_PREFIX: &[u8] = &[6, 1];

/// Monta a string do QR code no formato atual:
/// `https://wa.me/settings/linked_devices#ref,noise,identidade,adv,tipo`.
pub(crate) fn make_qr_data(shared: &Arc<Shared>, ref_bytes: &[u8]) -> String {
    let device = shared
        .device
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let b64 = base64::engine::general_purpose::STANDARD;
    let noise = b64.encode(device.noise_key.public);
    let identity = b64.encode(device.identity.public);
    let adv = b64.encode(device.adv_secret);
    let ref_str = String::from_utf8_lossy(ref_bytes);
    format!("https://wa.me/settings/linked_devices#{ref_str},{noise},{identity},{adv},9")
}

/// Processa o `pair-success`: valida HMAC e assinatura de conta, gera a
/// assinatura do dispositivo, persiste credenciais e confirma ao servidor.
pub(crate) async fn handle_pair_success(
    client: &Client,
    node: &Node,
    pair_success: &Node,
) -> Result<()> {
    let device_identity_bytes = pair_success
        .get_child("device-identity")
        .and_then(|c| c.content_bytes().map(<[u8]>::to_vec))
        .ok_or_else(|| ClientError::Pairing("sem device-identity".into()))?;
    let jid_str = pair_success
        .get_child("device")
        .and_then(|c| c.attr_string("jid"))
        .ok_or_else(|| ClientError::Pairing("sem jid".into()))?;
    let lid = pair_success
        .get_child("device")
        .and_then(|c| c.attr_string("lid"));
    let business_name = pair_success
        .get_child("biz")
        .and_then(|c| c.attr_string("name"));
    let platform = pair_success
        .get_child("platform")
        .and_then(|c| c.attr_string("name"));
    let req_id = node
        .attr_string("id")
        .ok_or_else(|| ClientError::Pairing("sem id".into()))?;

    let container = wa::AdvSignedDeviceIdentityHmac::decode(device_identity_bytes.as_slice())
        .map_err(|_| ClientError::Pairing("container inválido".into()))?;
    let details = container
        .details
        .as_deref()
        .ok_or_else(|| ClientError::Pairing("sem details".into()))?;
    let their_hmac = container
        .hmac
        .as_deref()
        .ok_or_else(|| ClientError::Pairing("sem hmac".into()))?;

    // valida o HMAC com o segredo adv local
    let adv_secret = client.device().adv_secret;
    #[allow(clippy::expect_used)]
    let mut mac = <HmacSha256 as Mac>::new_from_slice(&adv_secret).expect("hmac");
    mac.update(details);
    let expected = mac.finalize().into_bytes();
    if !bool::from(subtle::ConstantTimeEq::ct_eq(&expected[..], their_hmac)) {
        send_pair_error(client, &req_id, 401, "hmac-mismatch").await;
        return Err(ClientError::Pairing("HMAC inválido".into()));
    }

    let device_identity = wa::AdvSignedDeviceIdentity::decode(details)
        .map_err(|_| ClientError::Pairing("device identity inválida".into()))?;
    let raw_details = device_identity
        .details
        .as_deref()
        .ok_or_else(|| ClientError::Pairing("sem details internos".into()))?;
    let account_sig_key: [u8; 32] = device_identity
        .account_signature_key
        .as_deref()
        .and_then(|k| <[u8; 32]>::try_from(k).ok())
        .ok_or_else(|| ClientError::Pairing("sem account signature key".into()))?;
    let account_sig: [u8; 64] = device_identity
        .account_signature
        .as_deref()
        .and_then(|s| <[u8; 64]>::try_from(s).ok())
        .ok_or_else(|| ClientError::Pairing("sem account signature".into()))?;

    // verifica a assinatura da conta do telefone sobre os detalhes + identidade
    let local_identity = client.device().identity;
    let mut message = Vec::with_capacity(raw_details.len() + 64);
    message.extend_from_slice(ADV_ACCOUNT_SIGNATURE_PREFIX);
    message.extend_from_slice(raw_details);
    message.extend_from_slice(&local_identity.public);
    if rz_signal::xeddsa_verify(&account_sig_key, &message, &account_sig).is_err() {
        send_pair_error(client, &req_id, 401, "signature-mismatch").await;
        return Err(ClientError::Pairing("assinatura de conta inválida".into()));
    }

    // assina como dispositivo: prefixo + details + identidade + account key
    let mut device_msg = Vec::with_capacity(raw_details.len() + 96);
    device_msg.extend_from_slice(ADV_DEVICE_SIGNATURE_PREFIX);
    device_msg.extend_from_slice(raw_details);
    device_msg.extend_from_slice(&local_identity.public);
    device_msg.extend_from_slice(&account_sig_key);
    let mut randomness = [0u8; 64];
    #[allow(clippy::expect_used)]
    getrandom::fill(&mut randomness).expect("rng");
    let device_sig = rz_signal::xeddsa_sign(&local_identity.private, &device_msg, &randomness);

    let self_signed = wa::AdvSignedDeviceIdentity {
        details: device_identity.details.clone(),
        account_signature_key: None,
        account_signature: device_identity.account_signature.clone(),
        device_signature: Some(device_sig.to_vec()),
    };
    let self_signed_bytes = self_signed.encode_to_vec();

    // índice de chave vindo dos detalhes do dispositivo
    let key_index = wa::AdvDeviceIdentity::decode(raw_details)
        .ok()
        .and_then(|d| d.key_index)
        .unwrap_or(0);

    // guarda a identidade do aparelho principal do telefone
    let main_lid = lid
        .as_deref()
        .and_then(|l| l.parse::<Jid>().ok())
        .map(|mut j| {
            j.device = 0;
            j
        });
    if let Some(main_lid) = &main_lid {
        client
            .store()
            .save_identity(&main_lid.signal_address(), &account_sig_key)?;
    }

    // persiste credenciais completas
    let account_bytes = wa::AdvSignedDeviceIdentity {
        details: device_identity.details.clone(),
        account_signature_key: device_identity.account_signature_key.clone(),
        account_signature: device_identity.account_signature.clone(),
        device_signature: Some(device_sig.to_vec()),
    }
    .encode_to_vec();
    let lid_clone = lid.clone();
    let business_clone = business_name.clone();
    let platform_clone = platform.clone();
    let jid_clone = jid_str.clone();
    client.update_device(move |d| {
        d.jid = Some(jid_clone);
        d.lid = lid_clone;
        d.business_name = business_clone;
        d.platform = platform_clone;
        d.account = Some(account_bytes);
    })?;

    // mapeia PN↔LID próprio — chaves sempre sem dispositivo nem servidor,
    // que é como lid_for_pn consulta
    if let Some(l) = &lid {
        let pn_user = jid_str.split('@').next().unwrap_or(&jid_str);
        let pn_user = pn_user.split(':').next().unwrap_or(pn_user);
        let lid_user = l.split('@').next().unwrap_or(l);
        let lid_user = lid_user.split(':').next().unwrap_or(lid_user);
        client.store().save_lid_mapping(pn_user, lid_user)?;
    }

    // confirmação final do pareamento — o servidor desconecta depois disso
    let confirm = Node::new("iq")
        .attr("to", NodeValue::Jid(Jid::new("", rz_binary::SERVER_USER)))
        .attr("type", "result")
        .attr("id", req_id.clone())
        .children(vec![Node::new("pair-device-sign").children(vec![
            Node::new("device-identity")
                .attr("key-index", key_index)
                .bytes(self_signed_bytes),
        ])]);
    client.send_node(&confirm).await?;

    client.emit(Event::PairSuccess { jid: jid_str });
    Ok(())
}

async fn send_pair_error(client: &Client, id: &str, code: u32, text: &str) {
    let node = Node::new("iq")
        .attr("to", NodeValue::Jid(Jid::new("", rz_binary::SERVER_USER)))
        .attr("type", "error")
        .attr("id", id)
        .children(vec![Node::new("error")
            .attr("code", code)
            .attr("text", text)]);
    let _ = client.send_node(&node).await;
}
