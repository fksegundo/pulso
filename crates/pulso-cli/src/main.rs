//! `pulso-cli`: daemon headless e cliente de linha de comando do Pulso.

mod daemon;
mod output;

use std::path::PathBuf;

use anyhow::Result;
use clap::{Parser, Subcommand};
use rz_control::{Command, ControlClient, MediaKind};

#[derive(Parser)]
#[command(
    name = "pulso-cli",
    version,
    about = "Controle o Pulso (WhatsApp) pela linha de comando"
)]
struct Cli {
    /// Socket de controle (padrão: $XDG_RUNTIME_DIR/pulso/control.sock)
    #[arg(long, global = true, env = "PULSO_SOCKET")]
    socket: Option<PathBuf>,
    /// Saída em JSON (ideal para scripts e agentes)
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    command: Sub,
}

#[derive(Subcommand)]
enum Sub {
    /// Sobe a sessão headless (pareia por QR no terminal se necessário)
    Daemon {
        /// Banco SQLite da conta (padrão: ~/.local/share/pulso-cli/pulso-cli.db)
        #[arg(long, env = "PULSO_DB")]
        db: Option<PathBuf>,
    },
    /// Estado da conexão
    Status,
    /// Envia texto
    Send {
        to: String,
        text: String,
        /// Responde (cita) a mensagem com este id
        #[arg(long)]
        reply: Option<String>,
    },
    /// Envia arquivo (tipo inferido pela extensão, ou use --kind)
    SendMedia {
        to: String,
        path: PathBuf,
        #[arg(long, value_parser = parse_kind)]
        kind: Option<MediaKind>,
        #[arg(long)]
        caption: Option<String>,
    },
    /// Reage a uma mensagem
    React {
        to: String,
        msg_id: String,
        emoji: String,
    },
    /// Edita uma mensagem sua
    Edit {
        to: String,
        msg_id: String,
        text: String,
    },
    /// Apaga uma mensagem para todos
    Revoke { to: String, msg_id: String },
    /// Lista conversas
    Chats {
        #[arg(long, default_value_t = 50)]
        limit: u32,
        /// Somente com mensagens não lidas
        #[arg(long)]
        unread: bool,
        #[arg(long)]
        filter: Option<String>,
    },
    /// Lista mensagens de uma conversa
    Messages {
        chat: String,
        #[arg(long, default_value_t = 50)]
        limit: u32,
    },
    /// Busca textual (FTS5)
    Search {
        query: String,
        #[arg(long, default_value_t = 20)]
        limit: u32,
    },
    /// Imprime eventos em tempo real (um JSON por linha)
    Listen {
        #[arg(long)]
        chat: Option<String>,
        /// Tipos separados por vírgula (ex.: message,receipt)
        #[arg(long, value_delimiter = ',')]
        events: Vec<String>,
    },
    /// Pede histórico antigo de uma conversa ao telefone
    Backfill { chat: String },
    /// Operações de grupo
    Group {
        #[command(subcommand)]
        action: GroupCmd,
    },
    /// Encerra um daemon em execução
    Stop,
    /// Diagnósticos de protocolo
    Debug {
        #[command(subcommand)]
        action: DebugCmd,
    },
}

#[derive(Subcommand)]
enum DebugCmd {
    /// Baixa a mídia de uma mensagem pelo pipeline real
    Download { msg_id: String },
    /// Compara a identidade servida pelo servidor (prekeys) dos devices
    Probe {
        #[arg(value_delimiter = ',')]
        jids: Vec<String>,
    },
    /// Força emissão de privacy token para um contato
    Tctoken { jid: String },
}

#[derive(Subcommand)]
enum GroupCmd {
    /// Cria grupo: group create "Assunto" 5511...,5521...
    Create {
        subject: String,
        #[arg(value_delimiter = ',')]
        members: Vec<String>,
    },
    /// Lista participantes
    Members { group: String },
}

fn parse_kind(s: &str) -> Result<MediaKind, String> {
    serde_json::from_value(serde_json::Value::String(s.to_lowercase()))
        .map_err(|_| "use: image, video, audio, ptt, document ou sticker".to_string())
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let socket = cli
        .socket
        .clone()
        .unwrap_or_else(rz_control::default_socket_path);

    let (command, kind) = match cli.command {
        Sub::Daemon { db } => return daemon::run(db, socket, cli.json).await,
        Sub::Status => (Command::Status, output::Kind::Status),
        Sub::Send { to, text, reply } => (
            Command::SendText {
                to,
                text,
                reply_to: reply,
            },
            output::Kind::Raw,
        ),
        Sub::SendMedia {
            to,
            path,
            kind,
            caption,
        } => {
            let path = std::fs::canonicalize(&path)?.to_string_lossy().into_owned();
            (
                Command::SendMedia {
                    to,
                    path,
                    kind,
                    caption,
                },
                output::Kind::Raw,
            )
        }
        Sub::React { to, msg_id, emoji } => {
            (Command::React { to, msg_id, emoji }, output::Kind::Raw)
        }
        Sub::Edit { to, msg_id, text } => (Command::Edit { to, msg_id, text }, output::Kind::Raw),
        Sub::Revoke { to, msg_id } => (Command::Revoke { to, msg_id }, output::Kind::Raw),
        Sub::Chats {
            limit,
            unread,
            filter,
        } => (
            Command::ListChats {
                limit: Some(limit),
                unread,
                filter,
            },
            output::Kind::Chats,
        ),
        Sub::Messages { chat, limit } => (
            Command::ListMessages {
                chat,
                limit: Some(limit),
            },
            output::Kind::Messages,
        ),
        Sub::Search { query, limit } => (
            Command::Search {
                query,
                limit: Some(limit),
            },
            output::Kind::Messages,
        ),
        Sub::Backfill { chat } => (Command::Backfill { chat }, output::Kind::Raw),
        Sub::Group {
            action: GroupCmd::Create { subject, members },
        } => (Command::CreateGroup { subject, members }, output::Kind::Raw),
        Sub::Group {
            action: GroupCmd::Members { group },
        } => (Command::GroupMembers { group }, output::Kind::Lines),
        Sub::Stop => (Command::Shutdown, output::Kind::Raw),
        Sub::Debug { action } => (
            match action {
                DebugCmd::Download { msg_id } => Command::DebugDownload { msg_id },
                DebugCmd::Probe { jids } => Command::DebugProbe { jids },
                DebugCmd::Tctoken { jid } => Command::DebugTctoken { jid },
            },
            output::Kind::Raw,
        ),
        Sub::Listen { chat, events } => {
            let mut c = ControlClient::connect(&socket).await?;
            c.subscribe(chat, events).await?;
            while let Some(ev) = c.next_event().await? {
                println!("{ev}");
            }
            return Ok(());
        }
    };

    let mut client = ControlClient::connect(&socket).await?;
    match client.call(command).await {
        Ok(data) => {
            output::print(&data, kind, cli.json);
            Ok(())
        }
        Err(e) => {
            if cli.json {
                println!(
                    "{}",
                    serde_json::json!({"ok": false, "error": e.to_string()})
                );
            } else {
                eprintln!("erro: {e}");
            }
            std::process::exit(1);
        }
    }
}
