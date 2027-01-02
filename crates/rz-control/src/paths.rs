//! Caminhos padrão (banco e socket/pipe de controle).

use std::path::PathBuf;

/// Endpoint de controle:
/// - Unix: `--socket` > `PULSO_SOCKET` > `$XDG_RUNTIME_DIR/pulso/control.sock` > `/tmp/pulso-<uid>/control.sock`.
/// - Windows: `--socket` > `PULSO_SOCKET` > `\\.\pipe\pulso-control-<USERNAME>`.
pub fn default_socket_path() -> PathBuf {
    if let Ok(p) = std::env::var("PULSO_SOCKET") {
        if !p.is_empty() {
            return PathBuf::from(p);
        }
    }
    #[cfg(unix)]
    {
        if let Ok(dir) = std::env::var("XDG_RUNTIME_DIR") {
            if !dir.is_empty() {
                return PathBuf::from(dir).join("pulso").join("control.sock");
            }
        }
        PathBuf::from(format!("/tmp/pulso-{}", uid())).join("control.sock")
    }
    #[cfg(windows)]
    {
        let user = std::env::var("USERNAME")
            .unwrap_or_else(|_| "user".into())
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '_'
                }
            })
            .collect::<String>();
        PathBuf::from(format!(r"\\.\pipe\pulso-control-{user}"))
    }
    #[cfg(not(any(unix, windows)))]
    {
        std::env::temp_dir().join("pulso").join("control.sock")
    }
}

#[cfg(unix)]
#[allow(unsafe_code)]
fn uid() -> u32 {
    // SAFETY: getuid não tem pré-condições nem falha
    unsafe { libc::getuid() }
}

/// Banco padrão do desktop:
/// - Unix: `$XDG_DATA_HOME/rustzap/rustzap.db` (ou `$HOME/.local/share/rustzap/rustzap.db`).
/// - Windows: `%LOCALAPPDATA%\Pulso\rustzap.db` (ou `%APPDATA%\Pulso\rustzap.db`).
pub fn default_db_path() -> PathBuf {
    #[cfg(windows)]
    {
        let base = std::env::var("LOCALAPPDATA")
            .or_else(|_| std::env::var("APPDATA"))
            .map(PathBuf::from)
            .unwrap_or_else(|_| std::env::temp_dir());
        base.join("Pulso").join("rustzap.db")
    }
    #[cfg(not(windows))]
    {
        let base = std::env::var("XDG_DATA_HOME").map_or_else(
            |_| {
                let home = std::env::var("HOME")
                    .unwrap_or_else(|_| std::env::temp_dir().to_string_lossy().into_owned());
                PathBuf::from(home).join(".local/share")
            },
            PathBuf::from,
        );
        base.join("rustzap").join("rustzap.db")
    }
}
