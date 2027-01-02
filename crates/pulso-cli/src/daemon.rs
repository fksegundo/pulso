//! Modo daemon: contas headless + servidor de controle sobre o hub.

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result};
use rz_control::ControlServer;
use rz_hub::{AccountEvent, AccountHub, AccountState};

fn cli_data_dir() -> PathBuf {
    #[cfg(windows)]
    {
        let base = std::env::var("LOCALAPPDATA")
            .or_else(|_| std::env::var("APPDATA"))
            .map(PathBuf::from)
            .unwrap_or_else(|_| std::env::temp_dir());
        base.join("Pulso").join("cli")
    }
    #[cfg(not(windows))]
    {
        let base = std::env::var("XDG_DATA_HOME").map_or_else(
            |_| {
                PathBuf::from(
                    std::env::var("HOME")
                        .unwrap_or_else(|_| std::env::temp_dir().to_string_lossy().into_owned()),
                )
                .join(".local/share")
            },
            PathBuf::from,
        );
        base.join("pulso-cli")
    }
}

fn render_qr(code: &str) -> String {
    qrcode::QrCode::new(code.as_bytes()).map_or_else(
        |_| code.to_string(),
        |q| {
            q.render::<qrcode::render::unicode::Dense1x2>()
                .quiet_zone(true)
                .build()
        },
    )
}

pub async fn run(db: Option<PathBuf>, socket: PathBuf, json: bool) -> Result<()> {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();

    // Se --db / PULSO_DB foi passado explicitamente (ex.: número secundário ou
    // teste E2E), isola o registro de contas ao lado desse arquivo para nunca
    // tocar nas contas de produção.
    let (accounts_dir, legacy) = db.map_or_else(
        || {
            let base = cli_data_dir();
            (base.join("accounts"), base.join("pulso-cli.db"))
        },
        |db_path| {
            let parent = db_path
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or_else(|| std::path::Path::new("."));
            let stem = db_path
                .file_stem()
                .and_then(|s| s.to_str())
                .filter(|s| !s.is_empty())
                .unwrap_or("pulso");
            (parent.join(format!("{stem}-accounts")), db_path)
        },
    );
    let hub = Arc::new(
        AccountHub::open(&accounts_dir, legacy.exists().then_some(legacy.as_path()))
            .context("abrir registro de contas")?,
    );

    let server = ControlServer::new(&socket).allow_shutdown(true);
    let shutdown = Arc::clone(&server.shutdown);
    let _server_task = server
        .spawn(Arc::clone(&hub))
        .with_context(|| format!("socket de controle {}", socket.display()))?;
    tracing::info!("socket de controle em {socket:?}");

    // eventos de auth/conexão para o operador (conteúdo de mensagens não é impresso)
    let mut events = hub.events();
    tokio::spawn(async move {
        loop {
            let ev = match events.recv().await {
                Ok(ev) => ev,
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            };
            match ev {
                AccountEvent::Qr {
                    account,
                    platform,
                    payload,
                } => {
                    if json {
                        println!(
                            "{}",
                            serde_json::json!({"event": "qr", "account": account, "platform": platform, "code": payload})
                        );
                    } else {
                        let instr = if platform == rz_hub::Platform::Telegram {
                            "Telegram → Configurações → Dispositivos → Conectar por QR"
                        } else {
                            "WhatsApp → Aparelhos conectados"
                        };
                        eprintln!(
                            "\n[{account}] Escaneie o QR em {instr}:\n{}",
                            render_qr(&payload)
                        );
                    }
                }
                AccountEvent::StateChanged {
                    account,
                    platform,
                    state,
                } => match state {
                    AccountState::Connected => {
                        tracing::info!("[{account}] {platform} conectado");
                    }
                    AccountState::Disconnected => {
                        tracing::warn!("[{account}] desconectado");
                    }
                    AccountState::LoggedOut => {
                        tracing::error!("[{account}] sessão revogada — login necessário de novo");
                    }
                    _ => {}
                },
                _ => {}
            }
        }
    });

    // conecta o que já estiver registrado; contas novas entram pelo socket
    hub.connect_all().await;

    #[cfg(unix)]
    {
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        tokio::select! {
            _ = tokio::signal::ctrl_c() => tracing::info!("SIGINT recebido"),
            _ = term.recv() => tracing::info!("SIGTERM recebido"),
            () = shutdown.notified() => tracing::info!("shutdown solicitado pelo socket"),
        }
    }
    #[cfg(not(unix))]
    {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => tracing::info!("Ctrl+C recebido"),
            () = shutdown.notified() => tracing::info!("shutdown solicitado pelo socket"),
        }
    }
    for entry in hub.accounts() {
        let _ = hub.disconnect_account(Some(&entry.id)).await;
    }
    #[cfg(unix)]
    let _ = std::fs::remove_file(&socket);
    Ok(())
}
