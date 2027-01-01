//! Modo daemon: contas headless + servidor de controle sobre o hub.

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result};
use rz_control::ControlServer;
use rz_hub::{AccountEvent, AccountHub, AccountState};

fn cli_data_dir() -> PathBuf {
    let base = std::env::var("XDG_DATA_HOME").map_or_else(
        |_| {
            PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| "/tmp".into()))
                .join(".local/share")
        },
        PathBuf::from,
    );
    base.join("pulso-cli")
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

pub async fn run(_db: Option<PathBuf>, socket: PathBuf, json: bool) -> Result<()> {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();

    // migração in-place: o pulso-cli.db legado (conta única) vira a conta
    // "principal" sem copiar arquivo nenhum — o WAL vai junto por estar
    // no mesmo diretório do banco original
    let base = cli_data_dir();
    let legacy = base.join("pulso-cli.db");
    let hub = Arc::new(
        AccountHub::open(
            &base.join("accounts"),
            legacy.exists().then_some(legacy.as_path()),
        )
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
        while let Ok(ev) = events.recv().await {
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

    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    tokio::select! {
        _ = tokio::signal::ctrl_c() => tracing::info!("SIGINT recebido"),
        _ = term.recv() => tracing::info!("SIGTERM recebido"),
        () = shutdown.notified() => tracing::info!("shutdown solicitado pelo socket"),
    }
    for entry in hub.accounts() {
        let _ = hub.disconnect_account(Some(&entry.id)).await;
    }
    let _ = std::fs::remove_file(&socket);
    Ok(())
}
