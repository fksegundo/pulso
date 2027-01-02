//! Fotos de perfil: IQ w:profile:picture com target + download direto da
//! CDN (sem cifra — a URL já é autorizada). Cache em disco + kv.

use rz_binary::{Jid, Node};

use crate::error::Result;
use crate::Client;

/// Baixa (ou reusa do cache) a foto de perfil de um chat. Devolve o
/// caminho local, ou None quando o contato não tem foto / erro.
pub async fn profile_picture(client: &Client, jid: &Jid) -> Result<Option<String>> {
    let key = format!("avatar:{}", jid.to_non_ad());
    if let Ok(Some(path)) = client.store().kv_get(&key) {
        if let Ok(text) = String::from_utf8(path) {
            if std::path::Path::new(&text).exists() {
                return Ok(Some(text));
            }
        }
    }
    // consultas de foto por LID voltam 404 — o catálogo de fotos é por PN.
    // resolvemos o par antes de consultar quando possível
    let mut query_jid = jid.to_non_ad();
    if query_jid.is_lid() {
        if let Ok(Some(pn)) = client.store().pn_for_lid(&query_jid.user) {
            if let Ok(pn_jid) = format!("{pn}@s.whatsapp.net").parse::<Jid>() {
                query_jid = pn_jid;
            }
        }
    }
    let server = Jid::new("", rz_binary::SERVER_USER);
    let id = client.next_request_id();
    let picture = Node::new("picture")
        .attr("query", "url")
        .attr("type", "image");
    let resp = client
        .send_iq_full(
            &id,
            "w:profile:picture",
            "get",
            &server,
            Some(&query_jid),
            vec![picture],
        )
        .await;
    let resp = match resp {
        Ok(r) => r,
        Err(e) => {
            // 401/404: sem foto ou sem permissão — marca para não repetir.
            // erros transitórios (rede, timeout) não queimam o marcador
            let permanente = matches!(
                &e,
                crate::error::ClientError::IqError { code, .. }
                    if code == "401" || code == "404" || code == "403"
            );
            if permanente {
                let _ = client
                    .store()
                    .kv_set(&format!("avatar-none:{}", jid.to_non_ad()), b"1");
            } else {
                let _ = client
                    .store()
                    .kv_delete(&format!("avatar-none:{}", jid.to_non_ad()));
            }
            tracing::debug!("sem foto de perfil para {jid}: {e}");
            return Ok(None);
        }
    };
    let Some(pic) = resp.get_child("picture") else {
        return Ok(None);
    };
    let Some(url) = pic.attr_string("url") else {
        return Ok(None);
    };
    let bytes = crate::media::http_get(&url).await?;
    if !is_valid_image_bytes(&bytes) {
        tracing::debug!("avatar ignorado para {jid}: resposta não é imagem válida");
        return Ok(None);
    }
    let dir = client.media_dir().join("avatars");
    let _ = std::fs::create_dir_all(&dir);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
    }
    let stem: String = jid
        .to_non_ad()
        .to_string()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let fname = format!("{stem}.jpg");
    let path = dir.join(fname);
    std::fs::write(&path, &bytes)
        .map_err(|e| crate::error::ClientError::Internal(format!("grava avatar: {e}")))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    }
    let path_str = path.to_string_lossy().into_owned();
    let _ = client.store().kv_set(&key, path_str.as_bytes());
    Ok(Some(path_str))
}

/// Força atualização da foto de perfil ignorando o cache local.
pub fn refresh_profile_picture_bg(client: &Client, jid_str: &str) {
    let store = client.store();
    let _ = store.kv_delete(&format!("avatar-none:{jid_str}"));
    let _ = store.kv_delete(&format!("avatar:{jid_str}"));
    fetch_profile_picture_bg(client, jid_str);
}

/// Atualiza a foto de perfil da nossa própria conta via IQ `w:profile:picture`.
pub async fn set_profile_picture(client: &Client, jpeg: &[u8]) -> Result<String> {
    let server = Jid::new("", rz_binary::SERVER_USER);
    let id = client.next_request_id();
    let picture = Node::new("picture")
        .attr("type", "image")
        .bytes(jpeg.to_vec());
    let _ = client
        .send_iq_full(
            &id,
            "w:profile:picture",
            "set",
            &server,
            None,
            vec![picture],
        )
        .await?;
    // Salva localmente sob nosso JID
    let own_jid = client.device().jid.map_or_else(
        || "me".into(),
        |j| {
            j.parse::<Jid>()
                .map(|p| p.to_non_ad().to_string())
                .unwrap_or(j)
        },
    );
    let dir = client.media_dir().join("avatars");
    let _ = std::fs::create_dir_all(&dir);
    let fname = format!("{}.jpg", own_jid.replace(['@', ':', '.'], "_"));
    let path = dir.join(fname);
    std::fs::write(&path, jpeg)
        .map_err(|e| crate::error::ClientError::Internal(format!("grava avatar próprio: {e}")))?;
    let path_str = path.to_string_lossy().into_owned();
    let _ = client
        .store()
        .kv_set(&format!("avatar:{own_jid}"), path_str.as_bytes());
    let _ = client.store().kv_delete(&format!("avatar-none:{own_jid}"));
    client.emit(crate::Event::AvatarReady {
        chat: own_jid,
        path: path_str.clone(),
    });
    Ok(path_str)
}

/// Atualiza o texto "Recado / Sobre" do próprio perfil via IQ `status`.
pub async fn set_profile_status(client: &Client, about: &str) -> Result<()> {
    let server = Jid::new("", rz_binary::SERVER_USER);
    let id = client.next_request_id();
    let status = Node::new("status").bytes(about.as_bytes().to_vec());
    let _ = client
        .send_iq_full(&id, "status", "set", &server, None, vec![status])
        .await?;
    let _ = client.store().kv_set("profile:about", about.as_bytes());
    Ok(())
}

/// Atualiza o nome de exibição (pushname) e anuncia presença imediatamente.
pub async fn update_pushname(client: &Client, name: &str) -> Result<()> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Ok(());
    }
    let _ = client.store().kv_set("pushname", trimmed.as_bytes());
    let node = Node::new("presence")
        .attr("type", "available")
        .attr("name", trimmed);
    client.send_node(&node).await
}

/// Versão em background: dispara o fetch uma única vez por chat e emite
/// evento ao final para a UI recarregar.
pub fn fetch_profile_picture_bg(client: &Client, jid_str: &str) {
    let none_key = format!("avatar-none:{jid_str}");
    let key = format!("avatar:{jid_str}");
    let store = client.store();
    if store.kv_get(&none_key).ok().flatten().is_some()
        || store.kv_get(&key).ok().flatten().is_some()
    {
        return;
    }
    let Ok(jid) = jid_str.parse::<Jid>() else {
        return;
    };
    let client2 = client.clone();
    let jid_str = jid_str.to_string();
    tokio::spawn(async move {
        match profile_picture(&client2, &jid).await {
            Ok(Some(path)) => {
                client2.emit(crate::Event::AvatarReady {
                    chat: jid_str,
                    path,
                });
            }
            Ok(None) => tracing::trace!("{jid_str} sem foto"),
            Err(e) => tracing::debug!("falha ao buscar avatar de {jid_str}: {e}"),
        }
    });
    // evita disparo duplo enquanto o fetch anterior está em voo
    let _ = client.store().kv_set(&none_key, b"pendente");
}

/// Valida assinatura de magic bytes para evitar gravar páginas HTML/404 como `.jpg`.
fn is_valid_image_bytes(bytes: &[u8]) -> bool {
    if bytes.len() < 12 {
        return false;
    }
    let is_jpeg = bytes[0] == 0xFF && bytes[1] == 0xD8 && bytes[2] == 0xFF;
    let is_png = &bytes[0..8] == b"\x89PNG\r\n\x1a\n";
    let is_webp = &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP";
    let is_gif = &bytes[0..6] == b"GIF87a" || &bytes[0..6] == b"GIF89a";
    is_jpeg || is_png || is_webp || is_gif
}
