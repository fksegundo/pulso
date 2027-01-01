//! Perfil próprio, avatares, contatos e encerramento de sessão.

use rz_tl::{Object, Value};

use crate::error::{Result, TgError};
use crate::{TgClient, TgEvent, TgState};

impl TgClient {
    /// Nome de exibição próprio (first + last).
    pub async fn update_profile_name(&self, first: &str, last: &str) -> Result<()> {
        let query = Object::new("account.updateProfile")
            .field("first_name", first)
            .field("last_name", last);
        self.invoke(&query).await?;
        Ok(())
    }

    /// Bio/status textual do perfil.
    pub async fn update_profile_about(&self, about: &str) -> Result<()> {
        let query = Object::new("account.updateProfile")
            .field("about", about)
            .field("flags", 4); // bit 2: about presente — sem first/last
        self.invoke(&query).await?;
        Ok(())
    }

    /// Username próprio (sem @) — string vazia remove.
    pub async fn update_username(&self, username: &str) -> Result<()> {
        let query = Object::new("account.updateUsername").field("username", username);
        self.invoke(&query).await?;
        Ok(())
    }

    /// Foto de perfil própria: upload como inputPhoto vinda de photos.uploadProfilePhoto.
    pub async fn set_profile_photo(&self, jpeg: &[u8]) -> Result<()> {
        // reusa o upload de arquivo do módulo media
        let file_id = {
            let mut b = [0u8; 8];
            getrandom::fill(&mut b).map_err(|_| TgError::Internal("rng".into()))?;
            i64::from_le_bytes(b)
        };
        let parts = jpeg.len().div_ceil(512 * 1024).max(1) as i32;
        for (index, chunk) in jpeg.chunks(512 * 1024).enumerate() {
            let query = Object::new("upload.saveFilePart")
                .field("file_id", file_id)
                .field("file_part", index as i32)
                .field("bytes", chunk.to_vec());
            self.invoke(&query).await?;
        }
        let input_file = Object::new("inputFile")
            .field("id", file_id)
            .field("parts", parts)
            .field("name", "photo.jpg")
            .field("md5_checksum", "");
        let query = Object::new("photos.uploadProfilePhoto").field("file", input_file);
        self.invoke(&query).await?;
        Ok(())
    }

    /// Baixa a foto de perfil de um peer para `<media>/avatars/`.
    /// Devolve o caminho ou None quando o peer não tem foto.
    pub async fn download_avatar(&self, peer_key: &str) -> Result<Option<String>> {
        // photos do usuário: users.getFullUser traz profile_photo com id/location
        let query = if peer_key.starts_with("tg:user:") {
            let user = self.input_user(peer_key)?;
            Object::new("users.getFullUser").field("id", user)
        } else {
            return Ok(None);
        };
        let full = self.invoke(&query).await?;
        if let Some(users) = full.get_vector("users") {
            crate::peers::ingest_users(self, users);
        }
        let photo = full
            .get_object("full_user")
            .and_then(|f| f.get_object("profile_photo"));
        let Some(photo) = photo else { return Ok(None) };
        if photo.name != "photo" {
            return Ok(None);
        }
        let file_reference = photo
            .get_bytes("file_reference")
            .ok_or_else(|| TgError::Internal("avatar sem file_reference".into()))?
            .to_vec();
        let location = Object::new("inputPhotoFileLocation")
            .field("id", photo.get_i64("id").unwrap_or(0))
            .field("access_hash", photo.get_i64("access_hash").unwrap_or(0))
            .field("file_reference", file_reference)
            .field("thumb_size", "a");
        let query = Object::new("upload.getFile")
            .field("location", location)
            .field("offset", 0i64)
            .field("limit", 1024 * 512)
            .flag("precise", true);
        let result = self.invoke(&query).await?;
        if result.name != "upload.file" {
            return Ok(None);
        }
        let data = result.get_bytes("bytes").unwrap_or(&[]);
        if data.is_empty() {
            return Ok(None);
        }
        let dir = self.shared().media_dir.join("avatars");
        std::fs::create_dir_all(&dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
        }
        let safe: String = peer_key
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        let path = dir.join(format!("{safe}.jpg"));
        std::fs::write(&path, data)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
        }
        let path_str = path.to_string_lossy().into_owned();
        self.emit(TgEvent::AvatarReady {
            chat: peer_key.to_string(),
            path: path_str.clone(),
        });
        Ok(Some(path_str))
    }

    /// Importa contatos da agenda (números de telefone com nome).
    /// Devolve quantos foram importados e ingere os users retornados.
    pub async fn import_contacts(&self, contacts: &[(String, String, String)]) -> Result<u32> {
        let objects: Vec<Value> = contacts
            .iter()
            .map(|(phone, first, last)| {
                Value::Object(
                    Object::new("inputPhoneContact")
                        .field("client_id", 0i64)
                        .field("phone", phone.clone())
                        .field("first_name", first.clone())
                        .field("last_name", last.clone()),
                )
            })
            .collect();
        if objects.is_empty() {
            return Ok(0);
        }
        let query = Object::new("contacts.importContacts").field("contacts", objects);
        let result = self.invoke(&query).await?;
        result.get_vector("users").map_or(Ok(0), |users| {
            crate::peers::ingest_users(self, users);
            Ok(users.len() as u32)
        })
    }

    /// Contatos da conta no Telegram.
    pub async fn get_contacts(&self) -> Result<Vec<String>> {
        let query = Object::new("contacts.getContacts").field("hash", 0i64);
        let result = self.invoke(&query).await?;
        let keys = result.get_vector("users").map_or_else(Vec::new, |users| {
            crate::peers::ingest_users(self, users);
            users
                .iter()
                .filter_map(Value::as_object)
                .filter_map(|u| u.get_i64("id"))
                .map(|id| rz_store::tg_peer_key("user", id))
                .collect()
        });
        Ok(keys)
    }

    /// Verifica quais números de telefone têm conta no Telegram.
    /// Devolve os `peer_keys` encontrados.
    pub async fn check_numbers(&self, phones: &[String]) -> Result<Vec<String>> {
        let contacts: Vec<Value> = phones
            .iter()
            .map(|p| {
                Value::Object(
                    Object::new("inputPhoneContact")
                        .field("client_id", 0i64)
                        .field("phone", p.clone())
                        .field("first_name", "")
                        .field("last_name", ""),
                )
            })
            .collect();
        // importContacts com retorno deletando depois é invasivo; o correto
        // moderno é contacts.importContactTokens, mas nem toda conta tem —
        // aqui usamos import+delete que é o que os clientes fazem
        if contacts.is_empty() {
            return Ok(Vec::new());
        }
        let imported = self
            .invoke(&Object::new("contacts.importContacts").field("contacts", contacts))
            .await?;
        let mut found = Vec::new();
        if let Some(users) = imported.get_vector("users") {
            crate::peers::ingest_users(self, users);
            for u in users {
                if let Some(obj) = u.as_object() {
                    if let Some(id) = obj.get_i64("id") {
                        found.push(rz_store::tg_peer_key("user", id));
                    }
                }
            }
        }
        // limpa a agenda: deleteContacts com os users importados
        let input_users: Vec<Value> = found
            .iter()
            .filter_map(|key| self.input_user(key).ok())
            .map(Value::Object)
            .collect();
        if !input_users.is_empty() {
            let _ = self
                .invoke(&Object::new("contacts.deleteContacts").field("id", input_users))
                .await;
        }
        Ok(found)
    }

    /// Encerra a sessão no Telegram e limpa as credenciais locais —
    /// o histórico de mensagens permanece (igual ao `WhatsApp`).
    pub async fn logout(&self) -> Result<()> {
        if self.connection().await.is_some() {
            let _ = self.invoke(&Object::new("auth.logOut")).await;
        }
        self.disconnect().await;
        self.store().wipe_tg_session()?;
        self.set_state(TgState::LoggedOut);
        self.emit(TgEvent::LoggedOut);
        Ok(())
    }

    /// `peer_key` do próprio usuário.
    #[must_use]
    pub fn own_peer_key(&self) -> Option<String> {
        self.store()
            .tg_session()
            .ok()
            .flatten()
            .and_then(|s| s.user_id)
            .map(|id| rz_store::tg_peer_key("user", id))
    }

    /// Resumo do usuário autenticado para as UIs.
    #[must_use]
    pub fn me(&self) -> Option<TgMe> {
        let sess = self.store().tg_session().ok().flatten()?;
        Some(TgMe {
            user_id: sess.user_id?,
            username: sess.username,
            phone: sess.phone,
            display_name: sess.display_name,
            is_bot: sess.is_bot,
        })
    }
}

/// Identidade normalizada da conta autenticada.
#[derive(Clone, Debug)]
pub struct TgMe {
    pub user_id: i64,
    pub username: Option<String>,
    pub phone: Option<String>,
    pub display_name: Option<String>,
    pub is_bot: bool,
}
