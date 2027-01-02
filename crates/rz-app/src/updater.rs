//! Verificação e instalação assistida de atualizações via GitHub Releases.
//! Nunca baixa nem substitui binários sem permissão explícita do usuário.

#[cfg(unix)]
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
    pub sha256_url: Option<String>,
    #[allow(dead_code)]
    pub install_kind: InstallKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallKind {
    AppImage,
    Binary,
}

/// Modo de execução atual: `AppImage` (via `$APPIMAGE`) ou binário direto.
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

    let html_url = json.get("html_url").and_then(|v| v.as_str()).map_or_else(
        || format!("https://github.com/{GITHUB_REPO}/releases/latest"),
        String::from,
    );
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
    let sha256_url = picked.as_ref().and_then(|(name, _)| {
        let exact = format!("{name}.sha256");
        assets
            .iter()
            .find(|(n, _)| n == &exact || n.eq_ignore_ascii_case("SHA256SUMS"))
            .map(|(_, u)| u.clone())
    });

    Ok(Some(ReleaseInfo {
        version: tag.trim_start_matches('v').to_string(),
        html_url,
        notes,
        download_url: picked.as_ref().map(|(_, u)| u.clone()),
        asset_name: picked.map(|(n, _)| n),
        sha256_url,
        install_kind: kind,
    }))
}

/// Baixa e substitui o `AppImage` ou binário atual. Só deve ser chamado após confirmação do usuário.
pub async fn download_and_install(info: &ReleaseInfo) -> Result<PathBuf, String> {
    let dl_url = info
        .download_url
        .as_deref()
        .ok_or_else(|| "nenhum artefato compatível encontrado nesta release".to_string())?;
    if !dl_url.starts_with("https://") {
        return Err("URL de download deve usar HTTPS".to_string());
    }
    let asset_name = info.asset_name.as_deref().unwrap_or("pulso-update");
    if asset_name.is_empty()
        || asset_name.contains('/')
        || asset_name.contains('\\')
        || asset_name.contains("..")
    {
        return Err("nome de artefato inválido".to_string());
    }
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

    // Verifica integridade SHA-256 quando o artefato .sha256 / SHA256SUMS está publicado na release
    if let Some(sha_url) = info.sha256_url.as_deref() {
        if !sha_url.starts_with("https://") {
            return Err("URL de checksum deve usar HTTPS".to_string());
        }
        let sha_resp = client
            .get(sha_url)
            .header("User-Agent", format!("pulso/{CURRENT_VERSION}"))
            .send()
            .await
            .map_err(|e| format!("falha ao baixar checksum SHA-256: {e}"))?;
        if !sha_resp.status().is_success() {
            return Err(format!(
                "download do checksum retornou HTTP {}",
                sha_resp.status().as_u16()
            ));
        }
        let sha_text = sha_resp
            .text()
            .await
            .map_err(|e| format!("erro lendo checksum: {e}"))?;
        let expected = parse_expected_sha256(&sha_text, asset_name)
            .ok_or_else(|| "checksum SHA-256 não encontrado para este artefato".to_string())?;
        let actual = sha256_hex(&bytes);
        if actual != expected {
            return Err(format!(
                "checksum SHA-256 inválido (esperado {expected}, obtido {actual})"
            ));
        }
    }

    // Diretório temporário privado (0700) no mesmo filesystem do alvo (evita corrida em /tmp)
    let tmp_dir = tempfile::Builder::new()
        .prefix(".pulso-update-")
        .tempdir_in(parent)
        .map_err(|e| {
            format!(
                "sem permissão de escrita em {} — baixe manualmente pela página da release ({e})",
                parent.display()
            )
        })?;
    #[cfg(unix)]
    let _ = std::fs::set_permissions(tmp_dir.path(), std::fs::Permissions::from_mode(0o700));

    let downloaded = tmp_dir.path().join(asset_name);
    std::fs::write(&downloaded, &bytes)
        .map_err(|e| format!("erro gravando arquivo baixado: {e}"))?;

    let new_binary = if ends_with_ci(asset_name, ".tar.gz") || ends_with_ci(asset_name, ".tgz") {
        extract_binary_from_tar_gz(&downloaded, tmp_dir.path())?
    } else {
        downloaded
    };

    #[cfg(unix)]
    std::fs::set_permissions(&new_binary, std::fs::Permissions::from_mode(0o755))
        .map_err(|e| format!("erro ajustando permissão executável: {e}"))?;

    // Em Windows, executável em execução pode ser renomeado antes de gravar o novo
    #[cfg(windows)]
    {
        let backup = target.with_extension("old.exe");
        let _ = std::fs::remove_file(&backup);
        let _ = std::fs::rename(&target, &backup);
    }

    // Em Linux, rename no mesmo filesystem sobre o executável/AppImage em execução é atômico
    if let Err(e) = std::fs::rename(&new_binary, &target) {
        return Err(format!("falha ao substituir {}: {e}", target.display()));
    }

    Ok(target)
}

/// Sufixo com comparação case-insensitive — assets de release variam a
/// capitalização da extensão (`.AppImage`, `.tar.gz` vs `.TGZ`).
fn ends_with_ci(s: &str, suffix: &str) -> bool {
    s.len() >= suffix.len()
        && s.as_bytes()[s.len() - suffix.len()..].eq_ignore_ascii_case(suffix.as_bytes())
}

fn sha256_hex(data: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    use std::fmt::Write as _;
    let digest = Sha256::digest(data);
    digest.iter().fold(String::new(), |mut acc, b| {
        let _ = write!(acc, "{b:02x}");
        acc
    })
}

pub fn parse_expected_sha256(content: &str, asset_name: &str) -> Option<String> {
    let mut first_valid: Option<String> = None;
    for line in content.lines() {
        let mut parts = line.split_whitespace();
        let Some(hash) = parts.next() else { continue };
        if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        let hash_lower = hash.to_ascii_lowercase();
        if let Some(name) = parts.next() {
            let clean = name.trim_start_matches('*');
            let base = Path::new(clean)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or(clean);
            if base == asset_name {
                return Some(hash_lower);
            }
        } else if first_valid.is_none() {
            first_valid = Some(hash_lower);
        }
    }
    first_valid
}

fn extract_binary_from_tar_gz(archive_path: &Path, dest: &Path) -> Result<PathBuf, String> {
    let file =
        std::fs::File::open(archive_path).map_err(|e| format!("erro abrindo arquivo: {e}"))?;
    let gz = flate2::read::GzDecoder::new(file);
    let mut archive = tar::Archive::new(gz);
    let entries = archive
        .entries()
        .map_err(|e| format!("falha ao ler tar.gz: {e}"))?;

    for entry_res in entries {
        let mut entry = entry_res.map_err(|e| format!("entrada tar inválida: {e}"))?;
        if !entry.header().entry_type().is_file() {
            continue;
        }
        let path = entry
            .path()
            .map_err(|e| format!("caminho tar inválido: {e}"))?;
        // Rejeita paths absolutos ou com '..' (tar-slip)
        if path.is_absolute()
            || path
                .components()
                .any(|c| matches!(c, std::path::Component::ParentDir))
        {
            continue;
        }
        let Some(fname) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if matches!(fname, "pulso" | "rz-app") {
            let out_path = dest.join(fname);
            let mut out = std::fs::File::create(&out_path)
                .map_err(|e| format!("erro criando binário extraído: {e}"))?;
            std::io::copy(&mut entry, &mut out)
                .map_err(|e| format!("erro extraindo binário: {e}"))?;
            return Ok(out_path);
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
            .find(|(n, _)| ends_with_ci(n, ".appimage") && matches_arch(n))
            .or_else(|| assets.iter().find(|(n, _)| ends_with_ci(n, ".appimage")))
            .cloned(),
        InstallKind::Binary => {
            if cfg!(windows) {
                return assets
                    .iter()
                    .find(|(n, _)| {
                        (ends_with_ci(n, "-setup.exe") || ends_with_ci(n, ".exe"))
                            && matches_arch(n)
                    })
                    .or_else(|| assets.iter().find(|(n, _)| ends_with_ci(n, ".exe")))
                    .cloned();
            }
            if cfg!(target_os = "macos") {
                return assets
                    .iter()
                    .find(|(n, _)| {
                        (ends_with_ci(n, ".dmg") || n.to_lowercase().contains("macos"))
                            && matches_arch(n)
                    })
                    .or_else(|| assets.iter().find(|(n, _)| ends_with_ci(n, ".dmg")))
                    .cloned();
            }
            assets
                .iter()
                .find(|(n, _)| {
                    (ends_with_ci(n, ".tar.gz") || ends_with_ci(n, ".tgz"))
                        && n.to_lowercase().contains("linux")
                        && matches_arch(n)
                })
                .or_else(|| {
                    assets.iter().find(|(n, _)| {
                        !ends_with_ci(n, ".appimage")
                            && !ends_with_ci(n, ".sha256")
                            && matches_arch(n)
                    })
                })
                .cloned()
        }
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
            (
                "Pulso-0.2.0-x86_64-setup.exe".to_string(),
                "https://example/setup.exe".to_string(),
            ),
            (
                "Pulso-0.2.0-macos-arm64.dmg".to_string(),
                "https://example/macos.dmg".to_string(),
            ),
        ];
        assert_eq!(
            select_asset(&assets, InstallKind::AppImage, "x86_64").map(|(n, _)| n),
            Some("Pulso-0.2.0-x86_64.AppImage".to_string())
        );
        let (arch, expected_bin) = if cfg!(windows) {
            ("x86_64", "Pulso-0.2.0-x86_64-setup.exe")
        } else if cfg!(target_os = "macos") {
            ("aarch64", "Pulso-0.2.0-macos-arm64.dmg")
        } else {
            ("x86_64", "pulso-0.2.0-linux-x86_64.tar.gz")
        };
        assert_eq!(
            select_asset(&assets, InstallKind::Binary, arch).map(|(n, _)| n),
            Some(expected_bin.to_string())
        );
    }
}
