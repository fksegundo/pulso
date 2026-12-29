//! Caminhos padrão (banco e socket de controle).

use std::path::PathBuf;

/// Socket de controle: `--socket` > `PULSO_SOCKET` > `$XDG_RUNTIME_DIR/pulso/control.sock`
/// > `/tmp/pulso-<uid>.sock`.
pub fn default_socket_path() -> PathBuf {
    if let Ok(p) = std::env::var("PULSO_SOCKET") {
        if !p.is_empty() {
            return PathBuf::from(p);
        }
    }
    if let Ok(dir) = std::env::var("XDG_RUNTIME_DIR") {
        if !dir.is_empty() {
            return PathBuf::from(dir).join("pulso").join("control.sock");
        }
    }
    PathBuf::from(format!("/tmp/pulso-{}", uid())).join("control.sock")
}

#[allow(unsafe_code)]
fn uid() -> u32 {
    // SAFETY: getuid não tem pré-condições nem falha
    unsafe { libc::getuid() }
}

/// Banco padrão do desktop: `$XDG_DATA_HOME/rustzap/rustzap.db`.
pub fn default_db_path() -> PathBuf {
    let base = std::env::var("XDG_DATA_HOME").map_or_else(
        |_| {
            let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".into());
            PathBuf::from(home).join(".local/share")
        },
        PathBuf::from,
    );
    base.join("rustzap").join("rustzap.db")
}
