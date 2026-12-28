//! Verificação e instalação assistida de atualizações via GitHub Releases.
//! Nunca baixa nem substitui binários sem permissão explícita do usuário.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

pub const GITHUB_REPO: &str = "fksegundo/pulso";
pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Debug, Clone)]
pub struct ReleaseInfo {
    pub version: String,
    pub html_url: String,
    pub notes: String,
    pub download_url: Option<String>,
    pub asset_name: Option<String>,
    pub install_kind: InstallKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallKind {
    AppImage,
    Binary,
}

/// Modo de execução atual: AppImage (via `$APPIMAGE`) ou binário direto.
pub fn current_install_kind() -> InstallKind {
    if std::env::var_os("APPIMAGE").is_some() {
        InstallKind::AppImage
    } else {
        InstallKind::Binary
    }
}

/// Caminho do executável/AppImage que será substituído em uma atualização.
pub fn current_target_path() -> Result<PathBuf, String> {
    if let Some(appimage) = std::env::var_os("APPIMAGE") {
        let p = PathBuf::from(appimage);
        if p.exists() {
            return Ok(p);
        }
    }
    std::env::current_exe().map_err(|e| format!("não foi possível localizar executável atual: {e}"))
}

/// Consulta a última release no GitHub e retorna `Some(ReleaseInfo)` se houver versão mais nova.
pub async fn check_latest_release() -> Result<Option<ReleaseInfo>, String> {
    let url = format!("https://api.github.com/repos/{GITHUB_REPO}/releases/latest");
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(12))
        .build()
        .map_err(|e| format!("erro http: {e}"))?;

    let resp = client
        .get(&url)
        .header("User-Agent", format!("pulso/{CURRENT_VERSION}"))
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
        .map_err(|e| format!("falha ao consultar GitHub: {e}"))?;

    if resp.status().as_u16() == 404 {
        // Nenhuma release publicada ainda
        return Ok(None);
    }
    if !resp.status().is_success() {
        return Err(format!("GitHub retornou HTTP {}", resp.status().as_u16()));
    }

    let json: serde_json::Value = resp
        .json()
        .await
        .map_err(|e| format!("JSON inválido da release: {e}"))?;

    let tag = json
        .get("tag_name")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    if !is_newer_version(CURRENT_VERSION, tag) {
        return Ok(None);
    }

    let html_url = json
        .get("html_url")
        .and_then(|v| v.as_str())
        .map(String::from)
        .unwrap_or_else(|| format!("https://github.com/{GITHUB_REPO}/releases/latest"));
    let notes = json
        .get("body")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .lines()
        .take(8)
        .collect::<Vec<_>>()
        .join("\n");

    let kind = current_install_kind();
    let arch = std::env::consts::ARCH;
    let assets: Vec<(String, String)> = json
        .get("assets")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|a| {
                    let name = a.get("name")?.as_str()?.to_string();
                    let dl = a.get("browser_download_url")?.as_str()?.to_string();
                    Some((name, dl))
                })
                .collect()
        })
        .unwrap_or_default();

    let picked = select_asset(&assets, kind, arch);

    Ok(Some(ReleaseInfo {
        version: tag.trim_start_matches('v').to_string(),
        html_url,
        notes,
        download_url: picked.as_ref().map(|(_, u)| u.clone()),
        asset_name: picked.map(|(n, _)| n),
        install_kind: kind,
    }))
}

/// Baixa e substitui o AppImage ou binário atual. Só deve ser chamado após confirmação do usuário.
pub async fn download_and_install(info: &ReleaseInfo) -> Result<PathBuf, String> {
    let dl_url = info
        .download_url
        .as_deref()
        .ok_or_else(|| "nenhum artefato compatível encontrado nesta release".to_string())?;
    let asset_name = info.asset_name.as_deref().unwrap_or("pulso-update");
    let target = current_target_path()?;

    let parent = target
        .parent()
        .ok_or_else(|| "diretório de destino inválido".to_string())?;

    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(180))
        .build()
        .map_err(|e| format!("erro http: {e}"))?;

    let resp = client
        .get(dl_url)
        .header("User-Agent", format!("pulso/{CURRENT_VERSION}"))
        .send()
        .await
        .map_err(|e| format!("falha ao baixar atualização: {e}"))?;

    if !resp.status().is_success() {
        return Err(format!("download retornou HTTP {}", resp.status().as_u16()));
    }

    let bytes = resp
        .bytes()
        .await
        .map_err(|e| format!("erro lendo download: {e}"))?;

    if bytes.len() < 1024 {
        return Err("arquivo baixado parece incompleto".to_string());
    }

    let tmp_dir = std::env::temp_dir().join(format!("pulso-update-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    std::fs::create_dir_all(&tmp_dir)
        .map_err(|e| format!("erro criando diretório temporário: {e}"))?;

    let downloaded = tmp_dir.join(asset_name);
    std::fs::write(&downloaded, &bytes)
        .map_err(|e| format!("erro gravando arquivo baixado: {e}"))?;

    let new_binary = if asset_name.ends_with(".tar.gz") || asset_name.ends_with(".tgz") {
        extract_binary_from_tar_gz(&downloaded, &tmp_dir)?
    } else {
        downloaded
    };

    std::fs::set_permissions(&new_binary, std::fs::Permissions::from_mode(0o755))
        .map_err(|e| format!("erro ajustando permissão executável: {e}"))?;

    let staged = parent.join(format!(".pulso-update-{}.tmp", std::process::id()));
    if std::fs::copy(&new_binary, &staged).is_err() {
        let _ = std::fs::remove_dir_all(&tmp_dir);
        return Err(format!(
            "sem permissão de escrita em {} — baixe manualmente pela página da release",
            parent.display()
        ));
    }
    let _ = std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o755));

    // Em Linux, rename sobre o executável/AppImage em execução é atômico e seguro
    if let Err(e) = std::fs::rename(&staged, &target) {
        let _ = std::fs::remove_file(&staged);
        let _ = std::fs::remove_dir_all(&tmp_dir);
        return Err(format!("falha ao substituir {}: {e}", target.display()));
    }

    let _ = std::fs::remove_dir_all(&tmp_dir);
    Ok(target)
}

fn extract_binary_from_tar_gz(archive: &Path, dest: &Path) -> Result<PathBuf, String> {
    let status = std::process::Command::new("tar")
        .arg("-xzf")
        .arg(archive)
        .arg("-C")
        .arg(dest)
        .status()
        .map_err(|e| format!("erro executando tar: {e}"))?;
    if !status.success() {
        return Err("falha ao extrair arquivo .tar.gz".to_string());
    }
    for candidate in ["pulso", "rz-app"] {
        let p = dest.join(candidate);
        if p.is_file() {
            return Ok(p);
        }
    }
    // Procura em um nível de subdiretório
    if let Ok(entries) = std::fs::read_dir(dest) {
        for entry in entries.flatten() {
            if entry.path().is_dir() {
                for candidate in ["pulso", "rz-app"] {
                    let p = entry.path().join(candidate);
                    if p.is_file() {
                        return Ok(p);
                    }
                }
            }
        }
    }
    Err("binário 'pulso' ou 'rz-app' não encontrado dentro do pacote".to_string())
}

pub fn parse_semver(raw: &str) -> Option<(u64, u64, u64)> {
    let clean = raw.trim().trim_start_matches('v').split('-').next()?;
    let mut parts = clean.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next().unwrap_or("0").parse().ok()?;
    let patch = parts.next().unwrap_or("0").parse().ok()?;
    Some((major, minor, patch))
}

pub fn is_newer_version(current: &str, candidate: &str) -> bool {
    match (parse_semver(current), parse_semver(candidate)) {
        (Some(c), Some(n)) => n > c,
        _ => false,
    }
}

pub fn select_asset(
    assets: &[(String, String)],
    kind: InstallKind,
    arch: &str,
) -> Option<(String, String)> {
    let arch_hints: &[&str] = match arch {
        "x86_64" => &["x86_64", "amd64"],
        "aarch64" => &["aarch64", "arm64"],
        other => &[other],
    };
    let matches_arch = |name: &str| {
        let lower = name.to_lowercase();
        arch_hints.iter().any(|h| lower.contains(h))
    };

    match kind {
        InstallKind::AppImage => assets
            .iter()
            .find(|(n, _)| n.ends_with(".AppImage") && matches_arch(n))
            .or_else(|| assets.iter().find(|(n, _)| n.ends_with(".AppImage")))
            .cloned(),
        InstallKind::Binary => assets
            .iter()
            .find(|(n, _)| {
                (n.ends_with(".tar.gz") || n.ends_with(".tgz"))
                    && n.to_lowercase().contains("linux")
                    && matches_arch(n)
            })
            .or_else(|| {
                assets.iter().find(|(n, _)| {
                    !n.ends_with(".AppImage") && !n.ends_with(".sha256") && matches_arch(n)
                })
            })
            .cloned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semver_comparacao() {
        assert_eq!(parse_semver("v0.2.1"), Some((0, 2, 1)));
        assert_eq!(parse_semver("1.0.0-rc1"), Some((1, 0, 0)));
        assert!(is_newer_version("0.0.1", "v0.1.0"));
        assert!(is_newer_version("0.1.0", "0.1.1"));
        assert!(!is_newer_version("0.2.0", "v0.2.0"));
        assert!(!is_newer_version("0.2.0", "v0.1.9"));
    }

    #[test]
    fn selecao_de_artefato() {
        let assets = vec![
            (
                "Pulso-0.2.0-x86_64.AppImage".to_string(),
                "https://example/appimage".to_string(),
            ),
            (
                "pulso-0.2.0-linux-x86_64.tar.gz".to_string(),
                "https://example/tarball".to_string(),
            ),
        ];
        assert_eq!(
            select_asset(&assets, InstallKind::AppImage, "x86_64").map(|(n, _)| n),
            Some("Pulso-0.2.0-x86_64.AppImage".to_string())
        );
        assert_eq!(
            select_asset(&assets, InstallKind::Binary, "x86_64").map(|(n, _)| n),
            Some("pulso-0.2.0-linux-x86_64.tar.gz".to_string())
        );
    }
}
