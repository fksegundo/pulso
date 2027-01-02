//! Mídia: download e upload cifrado AES-CBC com chaves expandidas por `HKDF`.
//!
//! Chaves: `HKDF`-SHA256(mediaKey, salt=nil, info=appInfo, 112) →
//! iv[0:16], cipher[16:48], mac[48:80], ref[80:112]. O arquivo cifrado traz
//! um trailer `HMAC-SHA256`(iv+ciphertext) truncado em 10 bytes.

use aes::cipher::{block_padding::Pkcs7, BlockModeDecrypt, BlockModeEncrypt, KeyIvInit};
use aes::Aes256;
use base64::Engine as _;
use hkdf::Hkdf;
use hmac::{Hmac, Mac};
use rz_binary::{Jid, Node};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

use crate::error::{ClientError, Result};
use crate::Client;

type HmacSha256 = Hmac<Sha256>;

const MEDIA_HMAC_LEN: usize = 10;

/// Tipo de mídia — o valor é a string exata de `info` do `HKDF`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MediaType {
    Image,
    Video,
    Audio,
    Document,
    History,
    AppState,
    GroupHistory,
    StickerPack,
    LinkThumbnail,
}

impl MediaType {
    pub fn hkdf_info(self) -> &'static [u8] {
        match self {
            Self::Image => b"WhatsApp Image Keys",
            Self::Video => b"WhatsApp Video Keys",
            Self::Audio => b"WhatsApp Audio Keys",
            Self::Document => b"WhatsApp Document Keys",
            Self::History => b"WhatsApp History Keys",
            Self::AppState => b"WhatsApp App State Keys",
            Self::GroupHistory => b"Group History",
            Self::StickerPack => b"WhatsApp Sticker Pack Keys",
            Self::LinkThumbnail => b"WhatsApp Link Thumbnail Keys",
        }
    }

    /// O `mmsType` do caminho de upload.
    pub fn mms_type(self) -> &'static str {
        match self {
            Self::Image => "image",
            Self::Video => "video",
            Self::Audio => "audio",
            Self::Document => "document",
            Self::History => "md-msg-hist",
            Self::AppState => "md-app-state",
            Self::GroupHistory => "group-history",
            Self::StickerPack => "sticker-pack",
            Self::LinkThumbnail => "thumbnail-link",
        }
    }
}

struct MediaKeys {
    iv: [u8; 16],
    cipher: [u8; 32],
    mac: [u8; 32],
}

impl Drop for MediaKeys {
    fn drop(&mut self) {
        use zeroize::Zeroize;
        self.iv.zeroize();
        self.cipher.zeroize();
        self.mac.zeroize();
    }
}

fn expand_media_keys(media_key: &[u8], media_type: MediaType) -> Result<MediaKeys> {
    let hk = Hkdf::<Sha256>::new(None, media_key);
    let mut expanded = [0u8; 112];
    hk.expand(media_type.hkdf_info(), &mut expanded)
        .map_err(|_| ClientError::Internal("hkdf mídia".into()))?;
    let mut keys = MediaKeys {
        iv: [0; 16],
        cipher: [0; 32],
        mac: [0; 32],
    };
    keys.iv.copy_from_slice(&expanded[..16]);
    keys.cipher.copy_from_slice(&expanded[16..48]);
    keys.mac.copy_from_slice(&expanded[48..80]);
    Ok(keys)
}

fn media_mac(mac_key: &[u8; 32], iv: &[u8; 16], ciphertext: &[u8]) -> [u8; 32] {
    #[allow(clippy::expect_used)]
    let mut h = <HmacSha256 as Mac>::new_from_slice(mac_key).expect("hmac");
    h.update(iv);
    h.update(ciphertext);
    h.finalize().into_bytes().into()
}

/// Conexões de mídia: hosts e auth temporário para upload.
#[derive(Clone, Debug)]
pub struct MediaConn {
    pub auth: String,
    pub ttl: u64,
    pub fetched_at: std::time::Instant,
    pub hosts: Vec<String>,
}

impl MediaConn {
    fn expired(&self) -> bool {
        self.fetched_at.elapsed().as_secs() >= self.ttl
    }
}

/// Limite máximo de download de mídia (100 MiB) e GET auxiliar (16 MiB).
const MAX_MEDIA_DOWNLOAD_BYTES: usize = 100 * 1024 * 1024;
const MAX_AUX_HTTP_BYTES: usize = 16 * 1024 * 1024;

static HTTP_CLIENT: std::sync::LazyLock<reqwest::Client> = std::sync::LazyLock::new(|| {
    reqwest::Client::builder()
        .user_agent("Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36")
        .connect_timeout(std::time::Duration::from_secs(15))
        .timeout(std::time::Duration::from_secs(120))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap_or_else(|_| reqwest::Client::new())
});

fn http_client() -> reqwest::Client {
    HTTP_CLIENT.clone()
}

async fn read_response_capped(resp: reqwest::Response, max_bytes: usize) -> Result<Vec<u8>> {
    use futures_util::StreamExt;
    if let Some(len) = resp.content_length() {
        if len > max_bytes as u64 {
            return Err(ClientError::Internal(format!(
                "resposta HTTP excede limite ({len} > {max_bytes} bytes)"
            )));
        }
    }
    let mut out = Vec::new();
    let mut stream = resp.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| ClientError::Internal(format!("body: {e}")))?;
        if out.len().saturating_add(chunk.len()) > max_bytes {
            return Err(ClientError::Internal(format!(
                "resposta HTTP excedeu limite de {max_bytes} bytes"
            )));
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

/// Valida `direct_path` vindo de terceiros e monta URL restrita estritamente ao
/// `host` de mídia fornecido pelo servidor `WhatsApp` (previne SSRF zero-click).
pub(crate) fn build_media_url(host: &str, direct_path: &str) -> Result<String> {
    if !direct_path.starts_with('/')
        || direct_path.starts_with("//")
        || direct_path.bytes().any(|b| b <= 0x20 || b == b'\\')
    {
        return Err(ClientError::Internal("direct_path inválido".into()));
    }
    let raw = format!("https://{host}{direct_path}");
    let parsed =
        url::Url::parse(&raw).map_err(|_| ClientError::Internal("URL de mídia inválida".into()))?;
    if parsed.scheme() != "https"
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.host_str() != Some(host)
    {
        return Err(ClientError::Internal(
            "URL de mídia não corresponde ao host autorizado".into(),
        ));
    }
    Ok(parsed.into())
}

/// Busca (ou reusa) a configuração de hosts de mídia do servidor.
pub async fn media_conn(client: &Client) -> Result<MediaConn> {
    {
        let cache = client
            .shared
            .media_conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(mc) = &*cache {
            if !mc.expired() {
                return Ok(mc.clone());
            }
        }
    }
    let server = Jid::new("", rz_binary::SERVER_USER);
    let resp = client
        .send_iq("w:m", "set", &server, vec![Node::new("media_conn")])
        .await?;
    let mc_node = resp
        .get_child("media_conn")
        .ok_or_else(|| ClientError::Internal("resposta media_conn inválida".into()))?;
    let conn = MediaConn {
        auth: mc_node.attr_string("auth").unwrap_or_default(),
        ttl: mc_node
            .attr_string("ttl")
            .and_then(|t| t.parse().ok())
            .unwrap_or(3600),
        fetched_at: std::time::Instant::now(),
        hosts: mc_node
            .child_nodes()
            .iter()
            .filter(|c| c.tag == "host")
            .filter_map(|c| c.attr_string("hostname"))
            .collect(),
    };
    *client
        .shared
        .media_conn
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(conn.clone());
    Ok(conn)
}

/// Baixa e descriptografa mídia. `file_enc_sha256`/`media_key` vazios indicam
/// mídia sem cifragem (histórico antigo) — aí só o SHA256 plano é conferido.
/// GET simples sem cifra — avatares e URLs públicas de CDN.
pub async fn http_get(url: &str) -> Result<Vec<u8>> {
    let parsed = url::Url::parse(url).map_err(|_| ClientError::Internal("URL inválida".into()))?;
    if parsed.scheme() != "https" {
        return Err(ClientError::Internal(
            "apenas URLs https são permitidas".into(),
        ));
    }
    let resp = http_client()
        .get(parsed)
        .send()
        .await
        .map_err(|e| ClientError::Internal(format!("http get: {e}")))?;
    if !resp.status().is_success() {
        return Err(ClientError::Internal(format!("http {}", resp.status())));
    }
    read_response_capped(resp, MAX_AUX_HTTP_BYTES).await
}

pub async fn download_media(
    client: &Client,
    direct_path: &str,
    media_type: MediaType,
    media_key: &[u8],
    file_enc_sha256: &[u8],
    file_sha256: &[u8],
) -> Result<Vec<u8>> {
    let conn = media_conn(client).await?;
    let host = conn
        .hosts
        .first()
        .ok_or_else(|| ClientError::Internal("sem host de mídia".into()))?;
    let url = build_media_url(host, direct_path)?;

    let mut last_err = ClientError::Internal("sem tentativas".into());
    for attempt in 0..3u32 {
        match try_download(&url, media_type, media_key, file_enc_sha256, file_sha256).await {
            Ok(data) => return Ok(data),
            Err(e) => {
                tracing::debug!("tentativa {attempt} de download falhou: {e}");
                last_err = e;
                tokio::time::sleep(std::time::Duration::from_secs(attempt as u64 + 1)).await;
            }
        }
    }
    Err(last_err)
}

async fn try_download(
    url: &str,
    media_type: MediaType,
    media_key: &[u8],
    file_enc_sha256: &[u8],
    file_sha256: &[u8],
) -> Result<Vec<u8>> {
    let resp = http_client()
        .get(url)
        .header("Origin", "https://web.whatsapp.com")
        .header("Referer", "https://web.whatsapp.com/")
        .send()
        .await
        .map_err(|e| ClientError::Internal(format!("http: {e}")))?;
    if !resp.status().is_success() {
        return Err(ClientError::Internal(format!(
            "status {} no download",
            resp.status()
        )));
    }
    let data = read_response_capped(resp, MAX_MEDIA_DOWNLOAD_BYTES).await?;

    if media_key.is_empty() && file_enc_sha256.is_empty() {
        // mídia sem cifragem exige SHA-256 de integridade
        if file_sha256.len() != 32 {
            return Err(ClientError::Internal(
                "mídia plana sem fileSHA256 válido".into(),
            ));
        }
        let hash = Sha256::digest(&data);
        if !bool::from(hash.as_slice().ct_eq(file_sha256)) {
            return Err(ClientError::Internal(
                "sha256 de mídia plana inválido".into(),
            ));
        }
        return Ok(data);
    }

    // separa o trailer MAC de 10 bytes e confere o hash do arquivo cifrado
    if data.len() <= MEDIA_HMAC_LEN {
        return Err(ClientError::Internal("mídia curta demais".into()));
    }
    if file_enc_sha256.len() == 32 {
        let hash = Sha256::digest(&data);
        if !bool::from(hash.as_slice().ct_eq(file_enc_sha256)) {
            return Err(ClientError::Internal("fileEncSHA256 não confere".into()));
        }
    }
    let (ciphertext, mac) = data.split_at(data.len() - MEDIA_HMAC_LEN);
    let keys = expand_media_keys(media_key, media_type)?;
    let expected = media_mac(&keys.mac, &keys.iv, ciphertext);
    if !bool::from(expected[..MEDIA_HMAC_LEN].ct_eq(mac)) {
        return Err(ClientError::Internal("HMAC de mídia inválido".into()));
    }
    let plaintext = cbc::Decryptor::<Aes256>::new((&keys.cipher).into(), (&keys.iv).into())
        .decrypt_padded_vec::<Pkcs7>(ciphertext)
        .map_err(|_| ClientError::Internal("padding de mídia".into()))?;
    if file_sha256.len() == 32 {
        let hash = Sha256::digest(&plaintext);
        if !bool::from(hash.as_slice().ct_eq(file_sha256)) {
            return Err(ClientError::Internal("fileSHA256 não confere".into()));
        }
    }
    Ok(plaintext)
}

/// Resultado de upload: campos necessários para montar a mensagem de mídia.
#[derive(Clone, Debug)]
pub struct UploadResult {
    pub url: String,
    pub direct_path: String,
    pub media_key: Vec<u8>,
    pub file_sha256: Vec<u8>,
    pub file_enc_sha256: Vec<u8>,
    pub file_length: u64,
}

/// Criptografa e envia mídia para o servidor de upload.
pub async fn upload_media(
    client: &Client,
    plaintext: &[u8],
    media_type: MediaType,
) -> Result<UploadResult> {
    let mut media_key = vec![0u8; 32];
    #[allow(clippy::expect_used)]
    getrandom::fill(&mut media_key).expect("rng");
    let file_sha256 = Sha256::digest(plaintext).to_vec();
    let keys = expand_media_keys(&media_key, media_type)?;

    let ciphertext = cbc::Encryptor::<Aes256>::new((&keys.cipher).into(), (&keys.iv).into())
        .encrypt_padded_vec::<Pkcs7>(plaintext);
    let mac = media_mac(&keys.mac, &keys.iv, &ciphertext);
    let mut upload_data = ciphertext;
    upload_data.extend_from_slice(&mac[..MEDIA_HMAC_LEN]);
    let file_enc_sha256 = Sha256::digest(&upload_data).to_vec();

    let conn = media_conn(client).await?;
    let host = conn
        .hosts
        .first()
        .ok_or_else(|| ClientError::Internal("sem host de mídia".into()))?;
    let token = base64::engine::general_purpose::URL_SAFE.encode(&file_enc_sha256);
    let url = format!(
        "https://{host}/mms/{}/{token}?auth={}&token={token}",
        media_type.mms_type(),
        conn.auth
    );

    let resp = http_client()
        .post(&url)
        .header("Origin", "https://web.whatsapp.com")
        .header("Referer", "https://web.whatsapp.com/")
        .body(upload_data)
        .send()
        .await
        .map_err(|e| ClientError::Internal(format!("http upload: {e}")))?;
    if !resp.status().is_success() {
        return Err(ClientError::Internal(format!(
            "status {} no upload",
            resp.status()
        )));
    }
    let body: serde_json::Value = resp
        .json()
        .await
        .map_err(|e| ClientError::Internal(format!("json upload: {e}")))?;
    let result_url = body
        .get("url")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    let direct_path = body
        .get("direct_path")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    Ok(UploadResult {
        url: result_url,
        direct_path,
        media_key,
        file_sha256,
        file_enc_sha256,
        file_length: plaintext.len() as u64,
    })
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used)]
mod tests {
    use super::*;

    /// Roundtrip do formato de mídia do `WhatsApp`: cifra como o upload faz
    /// e verifica que a lógica do download recupera o plaintext — valida
    /// `HKDF`, AES-CBC, HMAC truncado e hashes sem precisar de rede.
    #[test]
    fn media_crypto_roundtrip() {
        let plaintext = b"foto de teste do rustzap \x00\x01\x02 binario";
        let media_key = [7u8; 32];
        let file_sha256 = Sha256::digest(plaintext).to_vec();
        let keys = expand_media_keys(&media_key, MediaType::Image).expect("expande");

        // lado do upload
        let ciphertext = cbc::Encryptor::<Aes256>::new((&keys.cipher).into(), (&keys.iv).into())
            .encrypt_padded_vec::<Pkcs7>(plaintext);
        let mac = media_mac(&keys.mac, &keys.iv, &ciphertext);
        let mut wire = ciphertext;
        wire.extend_from_slice(&mac[..MEDIA_HMAC_LEN]);
        let file_enc_sha256 = Sha256::digest(&wire).to_vec();

        // lado do download: separa mac, verifica, decifra
        let (body, mac_part) = wire.split_at(wire.len() - MEDIA_HMAC_LEN);
        assert_eq!(
            media_mac(&keys.mac, &keys.iv, body)[..MEDIA_HMAC_LEN],
            *mac_part
        );
        let mut buf = body.to_vec();
        let decrypted = cbc::Decryptor::<Aes256>::new((&keys.cipher).into(), (&keys.iv).into())
            .decrypt_padded::<Pkcs7>(&mut buf)
            .expect("padding válido")
            .to_vec();
        assert_eq!(decrypted, plaintext);
        assert_eq!(Sha256::digest(&decrypted).to_vec(), file_sha256);
        assert_ne!(file_enc_sha256, file_sha256); // enc hash é do cifrado

        // tipos diferentes derivam chaves diferentes (info do HKDF)
        let keys_audio = expand_media_keys(&media_key, MediaType::Audio).expect("expande");
        assert_ne!(keys.cipher, keys_audio.cipher);
    }
}
