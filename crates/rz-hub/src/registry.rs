//! Registro de contas: `accounts.json` com flock implícito por banco.
//!
//! O arquivo fica no diretório base das contas com permissão 0600 — contém
//! caminhos e credenciais de API do Telegram, nunca segredos de sessão
//! (esses vivem nos bancos individuais).

use std::path::{Path, PathBuf};

use crate::error::{HubError, Result};
use crate::Platform;

/// Entrada de uma conta registrada.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct AccountEntry {
    /// Id estável (8 chars hex aleatórios) — usado em rotas e eventos.
    pub id: String,
    /// Apelido editável pelo usuário.
    pub label: String,
    pub platform: Platform,
    /// Diretório da conta: `<dir>/account.db` (ou `session.db` legado) e
    /// `<dir>/media/`. Para o banco legado do Desktop o caminho aponta
    /// para o arquivo original — migrar in-place evita o desastre de
    /// copiar `.db` separado do `-wal`.
    pub db_path: PathBuf,
    /// Diretório de mídia explícito da conta.
    pub media_dir: PathBuf,
    /// Credenciais de API do Telegram (só plataforma telegram).
    #[serde(default)]
    pub tg_api_id: Option<i32>,
    #[serde(default)]
    pub tg_api_hash: Option<String>,
    /// Cor de destaque na UI (#rrggbb), opcional.
    #[serde(default)]
    pub color: Option<String>,
    pub created_at: i64,
}

/// Registro persistente das contas do usuário.
pub struct AccountRegistry {
    path: PathBuf,
    /// Diretório base onde novas contas criam subdiretórios.
    base_dir: PathBuf,
    entries: Vec<AccountEntry>,
    /// Id da conta padrão (usada quando o chamador não escolhe).
    default_id: Option<String>,
}

impl AccountRegistry {
    /// Carrega ou cria o registro em `<base>/accounts.json`.
    pub fn load(base_dir: &Path) -> Result<Self> {
        std::fs::create_dir_all(base_dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(base_dir, std::fs::Permissions::from_mode(0o700));
        }
        let path = base_dir.join("accounts.json");
        let (entries, default_id) = if path.exists() {
            let bytes = std::fs::read(&path)?;
            let value: serde_json::Value = serde_json::from_slice(&bytes)?;
            let entries = serde_json::from_value(
                value
                    .get("accounts")
                    .cloned()
                    .unwrap_or(serde_json::Value::Array(vec![])),
            )?;
            let default_id = value
                .get("default")
                .and_then(|v| v.as_str())
                .map(str::to_string);
            (entries, default_id)
        } else {
            (Vec::new(), None)
        };
        Ok(Self {
            path,
            base_dir: base_dir.to_path_buf(),
            entries,
            default_id,
        })
    }

    fn save(&self) -> Result<()> {
        let value = serde_json::json!({
            "version": 1,
            "default": self.default_id,
            "accounts": self.entries,
        });
        let bytes = serde_json::to_vec_pretty(&value)?;
        // escrita atômica com permissão restrita desde a criação (contém tg_api_hash)
        let tmp = self.path.with_extension("tmp");
        {
            use std::io::Write as _;
            let mut opts = std::fs::OpenOptions::new();
            opts.create(true).write(true).truncate(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            let mut f = opts.open(&tmp)?;
            f.write_all(&bytes)?;
            f.sync_all()?;
        }
        std::fs::rename(&tmp, &self.path)?;
        Ok(())
    }

    #[must_use]
    pub fn entries(&self) -> &[AccountEntry] {
        &self.entries
    }

    #[must_use]
    pub fn default_id(&self) -> Option<&str> {
        self.default_id.as_deref()
    }

    /// Resolve `id`, apelido ou `None` (padrão) para a entrada da conta.
    #[must_use]
    pub fn resolve(&self, id_or_label: Option<&str>) -> Option<&AccountEntry> {
        id_or_label.map_or_else(
            || {
                self.default_id
                    .as_ref()
                    .and_then(|id| self.entries.iter().find(|e| &e.id == id))
                    .or_else(|| self.entries.first())
            },
            |needle| {
                self.entries
                    .iter()
                    .find(|e| e.id == needle || e.label.eq_ignore_ascii_case(needle))
            },
        )
    }

    /// Registra nova conta. Para telegram exige credenciais de API.
    pub fn add(
        &mut self,
        platform: Platform,
        label: &str,
        tg_api_id: Option<i32>,
        tg_api_hash: Option<String>,
    ) -> Result<AccountEntry> {
        if platform == Platform::Telegram && (tg_api_id.is_none() || tg_api_hash.is_none()) {
            return Err(HubError::InvalidInput(
                "telegram exige api_id e api_hash".into(),
            ));
        }
        let id = generate_id();
        let dir = self.base_dir.join(&id);
        std::fs::create_dir_all(&dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
        }
        let suggested = suggest_color(platform, self.entries.len());
        let entry = AccountEntry {
            id: id.clone(),
            label: label.to_string(),
            platform,
            db_path: dir.join("account.db"),
            media_dir: dir.join("media"),
            tg_api_id,
            tg_api_hash,
            color: Some(suggested.to_string()),
            created_at: now(),
        };
        self.entries.push(entry.clone());
        if self.default_id.is_none() {
            self.default_id = Some(id);
        }
        self.save()?;
        Ok(entry)
    }

    /// Registra uma conta cujo banco já existe em `db_path` — migração
    /// in-place: nada é copiado, o WAL permanece íntegro junto ao banco.
    pub fn register_existing(
        &mut self,
        platform: Platform,
        label: &str,
        db_path: PathBuf,
        tg_api_id: Option<i32>,
        tg_api_hash: Option<String>,
    ) -> Result<AccountEntry> {
        if self.entries.iter().any(|e| e.db_path == db_path) {
            return Err(HubError::AccountExists(db_path.display().to_string()));
        }
        let id = generate_id();
        let media_dir = db_path
            .parent()
            .map_or_else(|| PathBuf::from("media"), |p| p.join("media"));
        let entry = AccountEntry {
            id: id.clone(),
            label: label.to_string(),
            platform,
            db_path,
            media_dir,
            tg_api_id,
            tg_api_hash,
            color: None,
            created_at: now(),
        };
        self.entries.push(entry.clone());
        if self.default_id.is_none() {
            self.default_id = Some(id);
        }
        self.save()?;
        Ok(entry)
    }

    pub fn remove(&mut self, id_or_label: &str) -> Result<AccountEntry> {
        let pos = self
            .entries
            .iter()
            .position(|e| e.id == id_or_label || e.label.eq_ignore_ascii_case(id_or_label))
            .ok_or_else(|| HubError::AccountNotFound(id_or_label.into()))?;
        let entry = self.entries.remove(pos);
        if self.default_id.as_deref() == Some(entry.id.as_str()) {
            self.default_id = self.entries.first().map(|e| e.id.clone());
        }
        self.save()?;
        Ok(entry)
    }

    /// Atualiza a cor da badge da conta (`#rrggbb`).
    pub fn set_color(&mut self, id_or_label: &str, color: &str) -> Result<()> {
        let trimmed = color.trim();
        let valid = trimmed.len() == 7
            && trimmed.starts_with('#')
            && trimmed[1..].chars().all(|c| c.is_ascii_hexdigit());
        if !valid {
            return Err(HubError::InvalidInput(
                "cor inválida — use formato #RRGGBB".into(),
            ));
        }
        let target = self
            .entries
            .iter_mut()
            .find(|e| e.id == id_or_label || e.label.eq_ignore_ascii_case(id_or_label))
            .ok_or_else(|| HubError::AccountNotFound(id_or_label.into()))?;
        target.color = Some(trimmed.to_ascii_lowercase());
        self.save()
    }

    pub fn rename(&mut self, id_or_label: &str, new_label: &str) -> Result<()> {
        let entry = self
            .entries
            .iter_mut()
            .find(|e| e.id == id_or_label || e.label.eq_ignore_ascii_case(id_or_label))
            .ok_or_else(|| HubError::AccountNotFound(id_or_label.into()))?;
        entry.label = new_label.to_string();
        self.save()
    }

    pub fn set_default(&mut self, id_or_label: &str) -> Result<()> {
        let entry = self
            .resolve(Some(id_or_label))
            .ok_or_else(|| HubError::AccountNotFound(id_or_label.into()))?;
        self.default_id = Some(entry.id.clone());
        self.save()
    }

    #[must_use]
    pub fn base_dir(&self) -> &Path {
        &self.base_dir
    }
}

/// Paleta sugerida baseada no tema Dracula para diferenciar contas na UI.
#[must_use]
pub fn suggest_color(platform: Platform, index: usize) -> &'static str {
    const WA_PALETTE: &[&str] = &[
        "#50fa7b", // verde
        "#bd93f9", // roxo
        "#ffb86c", // laranja
        "#ff5555", // vermelho
        "#f1fa8c", // amarelo
        "#ff79c6", // rosa
    ];
    const TG_PALETTE: &[&str] = &[
        "#8be9fd", // ciano
        "#ff79c6", // rosa
        "#bd93f9", // roxo
        "#ffb86c", // laranja
        "#50fa7b", // verde
        "#f1fa8c", // amarelo
    ];
    let pal = match platform {
        Platform::WhatsApp => WA_PALETTE,
        Platform::Telegram => TG_PALETTE,
    };
    pal[index % pal.len()]
}

fn generate_id() -> String {
    let mut b = [0u8; 4];
    if getrandom::fill(&mut b).is_err() {
        return format!("{:x}", now());
    }
    hex_encode(&b)
}

fn hex_encode(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes.iter().fold(String::new(), |mut acc, b| {
        let _ = write!(acc, "{b:02x}");
        acc
    })
}

fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used)]
mod tests {
    use super::*;

    fn temp_registry() -> (AccountRegistry, PathBuf) {
        use std::sync::atomic::{AtomicU64, Ordering};
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("rz-hub-test-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let reg = AccountRegistry::load(&dir).unwrap();
        (reg, dir)
    }

    #[test]
    fn ciclo_de_vida_do_registro() {
        let (mut reg, dir) = temp_registry();
        let wa = reg.add(Platform::WhatsApp, "pessoal", None, None).unwrap();
        assert_eq!(reg.entries().len(), 1);
        assert_eq!(reg.default_id(), Some(wa.id.as_str()));
        // telegram sem credenciais é rejeitado
        assert!(reg.add(Platform::Telegram, "tg", None, None).is_err());
        let tg = reg
            .add(
                Platform::Telegram,
                "trabalho",
                Some(12345),
                Some("hash".into()),
            )
            .unwrap();
        // resolve por id e por apelido case-insensitive
        assert_eq!(reg.resolve(Some(&tg.id)).unwrap().label, "trabalho");
        assert_eq!(reg.resolve(Some("TRABALHO")).unwrap().id, tg.id);
        assert_eq!(reg.resolve(None).unwrap().id, wa.id, "padrão é a primeira");
        // renomeia e troca padrão
        reg.rename(&tg.id, "empresa").unwrap();
        reg.set_default("empresa").unwrap();
        assert_eq!(reg.default_id(), Some(tg.id.as_str()));
        // persistência: recarrega do disco
        let reg2 = AccountRegistry::load(&dir).unwrap();
        assert_eq!(reg2.entries().len(), 2);
        assert_eq!(reg2.default_id(), Some(tg.id.as_str()));
        // remoção reatribui padrão
        let mut reg3 = AccountRegistry::load(&dir).unwrap();
        reg3.remove(&tg.id).unwrap();
        assert_eq!(reg3.default_id(), Some(wa.id.as_str()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn registro_in_place_nao_copia() {
        let (mut reg, dir) = temp_registry();
        // simula o rustzap.db legado existente
        let legacy = dir.join("rustzap.db");
        std::fs::write(&legacy, b"sqlite").unwrap();
        let entry = reg
            .register_existing(Platform::WhatsApp, "principal", legacy.clone(), None, None)
            .unwrap();
        assert_eq!(entry.db_path, legacy, "aponta para o arquivo original");
        assert_eq!(entry.media_dir, dir.join("media"));
        // duplicar o mesmo banco é erro
        assert!(reg
            .register_existing(Platform::WhatsApp, "dup", legacy, None, None)
            .is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn arquivo_tem_permissao_restrita() {
        let (mut reg, dir) = temp_registry();
        reg.add(Platform::WhatsApp, "x", None, None).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.join("accounts.json"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600, "accounts.json deve ser 0600");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
