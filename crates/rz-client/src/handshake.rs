//! Handshake Noise XX sobre websocket + construção do client payload.

use prost::Message;
use rz_noise::{NoiseCiphers, NoiseHandshake, WA_CERT_PUB_KEY};
use rz_proto::whatsapp as wa;
use rz_store::Device;

use crate::error::{ClientError, Result};

pub const WA_CERT_ISSUER_SERIAL: i64 = 0;

/// Versão do cliente web que nos apresentamos como. Atualizar junto com o
/// schema protobuf quando o servidor passar a exigir versão mais nova.
pub const WA_VERSION: (u32, u32, u32) = (2, 3000, 1_060_380_832);

fn version_hash() -> [u8; 16] {
    let text = format!("{}.{}.{}", WA_VERSION.0, WA_VERSION.1, WA_VERSION.2);
    let mut out = [0u8; 16];
    let digest = md5_compute(text.as_bytes());
    out.copy_from_slice(&digest);
    out
}

/// md5 simples — usado apenas para o build hash da versão, não é segurança.
#[allow(clippy::many_single_char_names)] // a,b,c,d,f,g seguem a notação do RFC 1321
fn md5_compute(data: &[u8]) -> [u8; 16] {
    // implementação mínima local evita mais uma dependência
    const S: [u32; 64] = [
        7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14, 20, 5,
        9, 14, 20, 5, 9, 14, 20, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 6, 10,
        15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
    ];
    const K: [u32; 64] = [
        0xd76a_a478,
        0xe8c7_b756,
        0x2420_70db,
        0xc1bd_ceee,
        0xf57c_0faf,
        0x4787_c62a,
        0xa830_4613,
        0xfd46_9501,
        0x6980_98d8,
        0x8b44_f7af,
        0xffff_5bb1,
        0x895c_d7be,
        0x6b90_1122,
        0xfd98_7193,
        0xa679_438e,
        0x49b4_0821,
        0xf61e_2562,
        0xc040_b340,
        0x265e_5a51,
        0xe9b6_c7aa,
        0xd62f_105d,
        0x0244_1453,
        0xd8a1_e681,
        0xe7d3_fbc8,
        0x21e1_cde6,
        0xc337_07d6,
        0xf4d5_0d87,
        0x455a_14ed,
        0xa9e3_e905,
        0xfcef_a3f8,
        0x676f_02d9,
        0x8d2a_4c8a,
        0xfffa_3942,
        0x8771_f681,
        0x6d9d_6122,
        0xfde5_380c,
        0xa4be_ea44,
        0x4bde_cfa9,
        0xf6bb_4b60,
        0xbebf_bc70,
        0x289b_7ec6,
        0xeaa1_27fa,
        0xd4ef_3085,
        0x0488_1d05,
        0xd9d4_d039,
        0xe6db_99e5,
        0x1fa2_7cf8,
        0xc4ac_5665,
        0xf429_2244,
        0x432a_ff97,
        0xab94_23a7,
        0xfc93_a039,
        0x655b_59c3,
        0x8f0c_cc92,
        0xffef_f47d,
        0x8584_5dd1,
        0x6fa8_7e4f,
        0xfe2c_e6e0,
        0xa301_4314,
        0x4e08_11a1,
        0xf753_7e82,
        0xbd3a_f235,
        0x2ad7_d2bb,
        0xeb86_d391,
    ];
    let mut state: [u32; 4] = [0x6745_2301, 0xefcd_ab89, 0x98ba_dcfe, 0x1032_5476];
    let bitlen = (data.len() as u64).wrapping_mul(8);
    let mut msg = data.to_vec();
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bitlen.to_le_bytes());
    for chunk in msg.as_chunks::<64>().0 {
        let mut m = [0u32; 16];
        for (i, w) in m.iter_mut().enumerate() {
            // chunks_exact(64) garante os 4 bytes — indexação direta sem unwrap
            *w = u32::from_le_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        let [mut a, mut b, mut c, mut d] = state;
        for i in 0..64 {
            let (f, g) = match i {
                0..=15 => ((b & c) | (!b & d), i),
                16..=31 => ((d & b) | (!d & c), (5 * i + 1) % 16),
                32..=47 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | !d), (7 * i) % 16),
            };
            let tmp = d;
            d = c;
            c = b;
            b = b.wrapping_add(
                a.wrapping_add(f)
                    .wrapping_add(K[i])
                    .wrapping_add(m[g])
                    .rotate_left(S[i]),
            );
            a = tmp;
        }
        state[0] = state[0].wrapping_add(a);
        state[1] = state[1].wrapping_add(b);
        state[2] = state[2].wrapping_add(c);
        state[3] = state[3].wrapping_add(d);
    }
    let mut out = [0u8; 16];
    for i in 0..4 {
        out[i * 4..i * 4 + 4].copy_from_slice(&state[i].to_le_bytes());
    }
    out
}

fn base_user_agent() -> wa::client_payload::UserAgent {
    wa::client_payload::UserAgent {
        platform: Some(wa::client_payload::user_agent::Platform::Web as i32),
        release_channel: Some(wa::client_payload::user_agent::ReleaseChannel::Release as i32),
        app_version: Some(wa::client_payload::user_agent::AppVersion {
            primary: Some(WA_VERSION.0),
            secondary: Some(WA_VERSION.1),
            tertiary: Some(WA_VERSION.2),
            quaternary: None,
            quinary: None,
        }),
        mcc: Some("000".into()),
        mnc: Some("000".into()),
        os_version: Some("0.1".into()),
        manufacturer: Some(String::new()),
        device: Some("Desktop".into()),
        os_build_number: Some("0.1".into()),
        phone_id: None,
        locale_language_iso6391: Some("en".into()),
        locale_country_iso31661_alpha2: Some("US".into()),
        device_board: None,
        device_exp_id: None,
        device_type: None,
        device_model_type: None,
        distribution_channel: None,
    }
}

fn base_payload() -> wa::ClientPayload {
    wa::ClientPayload {
        user_agent: Some(base_user_agent()),
        web_info: Some(wa::client_payload::WebInfo {
            web_sub_platform: Some(wa::client_payload::web_info::WebSubPlatform::WebBrowser as i32),
            ..Default::default()
        }),
        connect_type: Some(wa::client_payload::ConnectType::WifiUnknown as i32),
        connect_reason: Some(wa::client_payload::ConnectReason::UserActivated as i32),
        ..Default::default()
    }
}

pub fn device_props(os_name: &str, require_full_sync: bool) -> wa::DeviceProps {
    wa::DeviceProps {
        os: Some(os_name.into()),
        version: Some(wa::device_props::AppVersion {
            primary: Some(0),
            secondary: Some(1),
            tertiary: Some(0),
            quaternary: None,
            quinary: None,
        }),
        platform_type: Some(wa::device_props::PlatformType::Unknown as i32),
        require_full_sync: Some(require_full_sync),
        history_sync_config: Some(wa::device_props::HistorySyncConfig {
            full_sync_days_limit: None,
            full_sync_size_mb_limit: None,
            storage_quota_mb: Some(10240),
            inline_initial_payload_in_e2_ee_msg: Some(true),
            recent_sync_days_limit: None,
            support_call_log_history: Some(true),
            support_bot_user_agent_chat_history: Some(true),
            support_cag_reactions_and_polls: Some(true),
            support_biz_hosted_msg: Some(true),
            support_recent_sync_chunk_message_count_tuning: Some(true),
            support_hosted_group_msg: Some(true),
            support_fbid_bot_chat_history: Some(true),
            support_add_on_history_sync_migration: None,
            support_message_association: Some(true),
            support_group_history: Some(true),
            on_demand_ready: None,
            support_guest_chat: None,
            complete_on_demand_ready: None,
            thumbnail_sync_days_limit: Some(60),
            initial_sync_max_messages_per_chat: None,
            support_manus_history: Some(true),
            support_hatch_history: Some(true),
            ..Default::default()
        }),
        ..Default::default()
    }
}

/// Payload de registro: primeiro pareamento (sem usuário ainda).
pub fn registration_payload(
    device: &Device,
    os_name: &str,
    require_full_sync: bool,
) -> wa::ClientPayload {
    let mut payload = base_payload();
    let props = device_props(os_name, require_full_sync).encode_to_vec();
    payload.device_pairing_data = Some(wa::client_payload::DevicePairingRegistrationData {
        e_regid: Some(device.registration_id.to_be_bytes().to_vec()),
        e_keytype: Some(vec![5]),
        e_ident: Some(device.identity.public.to_vec()),
        e_skey_id: Some(device.signed_pre_key_id.to_be_bytes()[1..].to_vec()),
        e_skey_val: Some(device.signed_pre_key.public.to_vec()),
        e_skey_sig: Some(device.signed_pre_key_signature.to_vec()),
        build_hash: Some(version_hash().to_vec()),
        device_props: Some(props),
    });
    payload.passive = Some(false);
    payload.pull = Some(false);
    payload
}

/// Payload de login: reconexão de dispositivo já pareado.
pub fn login_payload(device: &Device) -> Result<wa::ClientPayload> {
    let mut payload = base_payload();
    let jid = device.jid.as_ref().ok_or(ClientError::NotPaired)?;
    let parsed: rz_binary::Jid = jid
        .parse()
        .map_err(|_| ClientError::Internal("jid inválido".into()))?;
    payload.username = Some(parsed.user_int());
    payload.device = Some(u32::from(parsed.device));
    payload.passive = Some(true);
    payload.pull = Some(true);
    payload.lid_db_migrated = Some(true);
    payload.lc = Some(1);
    Ok(payload)
}

pub struct HandshakeOutput {
    pub ciphers: NoiseCiphers,
    pub client_finish_frame: Vec<u8>,
}

/// Estado intermediário do handshake, dirigido pelo socket.
pub struct Handshake {
    noise: NoiseHandshake,
    ephemeral: rz_signal::KeyPair,
}

impl Handshake {
    pub fn new() -> Self {
        let ephemeral = rz_signal::KeyPair::generate();
        let mut noise = NoiseHandshake::new();
        noise.authenticate(&ephemeral.public);
        Self { noise, ephemeral }
    }

    /// Primeiro frame: `ClientHello` com a chave efêmera.
    pub fn client_hello(&self) -> Vec<u8> {
        wa::HandshakeMessage {
            client_hello: Some(wa::handshake_message::ClientHello {
                ephemeral: Some(self.ephemeral.public.to_vec()),
                ..Default::default()
            }),
            ..Default::default()
        }
        .encode_to_vec()
    }

    /// Processa o `ServerHello` e produz o `ClientFinish` + cifras de transporte.
    pub fn process_server_hello(
        mut self,
        response: &[u8],
        device: &Device,
        payload: &wa::ClientPayload,
    ) -> Result<HandshakeOutput> {
        let frame = wa::HandshakeMessage::decode(response).map_err(|_| ClientError::ProtoDecode)?;
        let hello = frame
            .server_hello
            .ok_or(ClientError::Noise(rz_noise::NoiseError::IncompleteResponse))?;
        let server_ephemeral: [u8; 32] = hello
            .ephemeral
            .as_deref()
            .and_then(|e| <[u8; 32]>::try_from(e).ok())
            .ok_or(ClientError::Noise(rz_noise::NoiseError::IncompleteResponse))?;
        let static_ciphertext = hello
            .r#static
            .ok_or(ClientError::Noise(rz_noise::NoiseError::IncompleteResponse))?;
        let cert_ciphertext = hello
            .payload
            .ok_or(ClientError::Noise(rz_noise::NoiseError::IncompleteResponse))?;

        self.noise.authenticate(&server_ephemeral);
        self.noise
            .mix_shared_secret(&self.ephemeral.private, &server_ephemeral)?;

        let static_plain = self.noise.decrypt(&static_ciphertext)?;
        let server_static: [u8; 32] = static_plain.as_slice().try_into().map_err(|_| {
            ClientError::Noise(rz_noise::NoiseError::InvalidLength {
                name: "server static",
                expected: 32,
                got: static_plain.len(),
            })
        })?;
        self.noise
            .mix_shared_secret(&self.ephemeral.private, &server_static)?;

        let cert_plain = self.noise.decrypt(&cert_ciphertext)?;
        verify_server_cert(&cert_plain, &server_static)?;

        let encrypted_pubkey = self.noise.encrypt(&device.noise_key.public)?;
        self.noise
            .mix_shared_secret(&device.noise_key.private, &server_ephemeral)?;

        let payload_encrypted = self.noise.encrypt(&payload.encode_to_vec())?;
        let finish = wa::HandshakeMessage {
            client_finish: Some(wa::handshake_message::ClientFinish {
                r#static: Some(encrypted_pubkey),
                payload: Some(payload_encrypted),
                ..Default::default()
            }),
            ..Default::default()
        }
        .encode_to_vec();

        Ok(HandshakeOutput {
            ciphers: self.noise.finish(),
            client_finish_frame: finish,
        })
    }
}

/// Verifica a cadeia de certificados Noise do servidor: raiz WA → intermediário
/// → folha, e a folha deve corresponder à chave estática decifrada.
pub fn verify_server_cert(cert_bytes: &[u8], server_static: &[u8; 32]) -> Result<()> {
    let chain = wa::CertChain::decode(cert_bytes).map_err(|_| ClientError::ProtoDecode)?;
    let intermediate = chain
        .intermediate
        .ok_or_else(|| ClientError::CertVerification("sem intermediário".into()))?;
    let leaf = chain
        .leaf
        .ok_or_else(|| ClientError::CertVerification("sem folha".into()))?;

    let int_details_raw = intermediate
        .details
        .as_deref()
        .ok_or_else(|| ClientError::CertVerification("detalhes do intermediário".into()))?;
    let int_sig: [u8; 64] = intermediate
        .signature
        .as_deref()
        .and_then(|s| <[u8; 64]>::try_from(s).ok())
        .ok_or_else(|| ClientError::CertVerification("assinatura do intermediário".into()))?;
    let leaf_details_raw = leaf
        .details
        .as_deref()
        .ok_or_else(|| ClientError::CertVerification("detalhes da folha".into()))?;
    let leaf_sig: [u8; 64] = leaf
        .signature
        .as_deref()
        .and_then(|s| <[u8; 64]>::try_from(s).ok())
        .ok_or_else(|| ClientError::CertVerification("assinatura da folha".into()))?;

    rz_signal::xeddsa_verify(&WA_CERT_PUB_KEY, int_details_raw, &int_sig).map_err(|e| {
        ClientError::CertVerification(format!("raiz não assina intermediário: {e}"))
    })?;

    let int_details = wa::cert_chain::noise_certificate::Details::decode(int_details_raw)
        .map_err(|_| ClientError::ProtoDecode)?;
    if int_details.issuer_serial != Some(WA_CERT_ISSUER_SERIAL as u32) {
        return Err(ClientError::CertVerification("serial do emissor".into()));
    }
    let int_key: [u8; 32] = int_details
        .key
        .as_deref()
        .and_then(|k| <[u8; 32]>::try_from(k).ok())
        .ok_or_else(|| ClientError::CertVerification("chave do intermediário".into()))?;

    rz_signal::xeddsa_verify(&int_key, leaf_details_raw, &leaf_sig).map_err(|e| {
        ClientError::CertVerification(format!("intermediário não assina folha: {e}"))
    })?;

    let leaf_details = wa::cert_chain::noise_certificate::Details::decode(leaf_details_raw)
        .map_err(|_| ClientError::ProtoDecode)?;
    if leaf_details.issuer_serial != int_details.serial {
        return Err(ClientError::CertVerification("serial da folha".into()));
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    for (details, name) in [(&int_details, "intermediário"), (&leaf_details, "folha")] {
        if let Some(nb) = details.not_before {
            if now < nb {
                return Err(ClientError::CertVerification(format!(
                    "certificado {name} ainda não é válido"
                )));
            }
        }
        if let Some(na) = details.not_after {
            if now > na {
                return Err(ClientError::CertVerification(format!(
                    "certificado {name} expirado"
                )));
            }
        }
    }

    let leaf_key = leaf_details
        .key
        .as_deref()
        .ok_or_else(|| ClientError::CertVerification("chave da folha".into()))?;
    if !bool::from(subtle::ConstantTimeEq::ct_eq(leaf_key, server_static)) {
        return Err(ClientError::CertVerification(
            "chave da folha difere da estática".into(),
        ));
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn md5_conhecido() {
        assert_eq!(hex(&md5_compute(b"")), "d41d8cd98f00b204e9800998ecf8427e");
        assert_eq!(
            hex(&md5_compute(b"abc")),
            "900150983cd24fb0d6963f7d28e17f72"
        );
    }

    fn hex(b: &[u8]) -> String {
        use std::fmt::Write as _;
        b.iter().fold(String::new(), |mut acc, x| {
            let _ = write!(acc, "{x:02x}");
            acc
        })
    }

    #[test]
    fn client_hello_tem_ephemeral() {
        let hs = Handshake::new();
        let frame = hs.client_hello();
        let decoded = wa::HandshakeMessage::decode(frame.as_slice()).unwrap();
        assert_eq!(decoded.client_hello.unwrap().ephemeral.unwrap().len(), 32);
    }
}
