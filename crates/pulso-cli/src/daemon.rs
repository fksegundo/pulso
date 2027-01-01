//! Modo daemon: sessão headless + servidor de controle.

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result};
use rz_client::{Client, Event};
use rz_control::ControlServer;
use rz_store::{Store, StoreError};

fn default_cli_db() -> PathBuf {
    let base = std::env::var("XDG_DATA_HOME").map_or_else(
        |_| {
            PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| "/tmp".into()))
                .join(".local/share")
        },
        PathBuf::from,
    );
    base.join("pulso-cli").join("pulso-cli.db")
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

    let db = db.unwrap_or_else(default_cli_db);
    if let Some(parent) = db.parent() {
        std::fs::create_dir_all(parent).with_context(|| format!("criar {parent:?}"))?;
    }
    let store = match Store::open_locked(&db) {
        Ok(s) => Arc::new(s),
        Err(StoreError::Locked(p)) => {
            anyhow::bail!(
                "o banco {db:?} já está em uso por outra instância (trava {p:?}). \
                 Duas instâncias na mesma conta corrompem a sessão — feche a outra primeiro."
            )
        }
        Err(e) => return Err(e.into()),
    };
    // mídia explicitamente por conta: <dir do banco>/media — mesmo local
    // que a instalação padrão já usava, sem copiar arquivos existentes.
    let media_dir = db
        .parent()
        .map(|d| d.join("media"))
        .unwrap_or_else(|| std::path::PathBuf::from("media"));
    let client = Client::new(Arc::clone(&store), media_dir)?;

    let server = ControlServer::new(&socket).allow_shutdown(true);
    let shutdown = Arc::clone(&server.shutdown);
    let _server_task = server
        .spawn(client.clone())
        .with_context(|| format!("socket de controle {socket:?}"))?;
    tracing::info!("socket de controle em {socket:?}");

    // eventos de pareamento/conexão para o operador (conteúdo de mensagens não é impresso)
    let mut events = client.events();
    tokio::spawn(async move {
        while let Ok(ev) = events.recv().await {
            match ev {
                Event::QrCode(code) => {
                    if json {
                        println!("{}", serde_json::json!({"event": "qr", "code": code}));
                    } else {
                        eprintln!(
                            "\nEscaneie o QR no WhatsApp > Aparelhos conectados:\n{}",
                            render_qr(&code)
                        );
                    }
                }
                Event::PairSuccess { jid } => tracing::info!("pareado como {jid}"),
                Event::PairError(e) => tracing::error!("falha no pareamento: {e}"),
                Event::Connected => tracing::info!("conectado"),
                Event::Disconnected { reason } => tracing::warn!("desconectado: {reason}"),
                Event::LoggedOut => {
                    tracing::error!("sessão revogada — apague o banco e pareie de novo")
                }
                _ => {}
            }
        }
    });

    let connector = client.clone();
    tokio::spawn(async move {
        if let Err(e) = connector.connect().await {
            tracing::error!("falha ao conectar: {e}");
        }
    });

    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    tokio::select! {
        _ = tokio::signal::ctrl_c() => tracing::info!("SIGINT recebido"),
        _ = term.recv() => tracing::info!("SIGTERM recebido"),
        () = shutdown.notified() => tracing::info!("shutdown solicitado pelo socket"),
    }
    client.disconnect().await;
    let _ = std::fs::remove_file(&socket);
    Ok(())
}
