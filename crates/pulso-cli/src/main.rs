//! `pulso-cli`: daemon headless e cliente de linha de comando do Pulso.

#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]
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
    /// Socket de controle (padrão: $`XDG_RUNTIME_DIR/pulso/control.sock`)
    #[arg(long, global = true, env = "PULSO_SOCKET")]
    socket: Option<PathBuf>,
    /// Saída em JSON (ideal para scripts e agentes)
    #[arg(long, global = true)]
    json: bool,
    /// Conta alvo por id ou apelido (padrão: conta padrão do daemon)
    #[arg(short, long, global = true, env = "PULSO_ACCOUNT")]
    account: Option<String>,
    /// Agrega todas as contas em listagens, busca e listen
    #[arg(long, global = true)]
    all: bool,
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
    /// Gerencia contas (`WhatsApp` e Telegram)
    Account {
        #[command(subcommand)]
        action: AccountCmd,
    },
    /// Login Telegram não-interativo (alternativa aos prompts do account login)
    TgPhone {
        /// Telefone com DDI: +5511999999999
        phone: String,
    },
    /// Valida o código Telegram recebido
    TgCode { code: String },
    /// Valida a senha 2FA do Telegram
    Tg2fa { password: String },
    /// Autentica bot do Telegram pelo token
    TgBot { token: String },
    /// Encaminha mensagens entre conversas (inclusive cross-account)
    Forward {
        /// Ids das mensagens (separados por vírgula)
        #[arg(value_delimiter = ',')]
        msg_ids: Vec<String>,
        /// Conversa de destino
        #[arg(long)]
        to: String,
        /// Conta de destino (padrão: mesma de origem)
        #[arg(long)]
        to_account: Option<String>,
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
enum AccountCmd {
    /// Lista contas com plataforma e estado
    List,
    /// Registra nova conta: account add whatsapp "pessoal" | telegram "trabalho" --tg-api-id N --tg-api-hash H
    Add {
        /// whatsapp ou telegram
        platform: String,
        /// Apelido da conta
        label: String,
        #[arg(long, env = "PULSO_TG_API_ID")]
        tg_api_id: Option<i32>,
        #[arg(long, env = "PULSO_TG_API_HASH")]
        tg_api_hash: Option<String>,
    },
    /// Remove conta do registro (não apaga arquivos)
    Remove { account: String },
    /// Define a conta padrão
    Default { account: String },
    /// Renomeia uma conta
    Rename { account: String, label: String },
    /// Conecta uma conta
    Connect {
        /// Conta alvo (padrão: a padrão)
        account: Option<String>,
    },
    /// Desconecta uma conta
    Disconnect { account: Option<String> },
    /// Encerra a sessão da conta (logout)
    Logout { account: Option<String> },
    /// Login interativo: QR ou telefone+código+senha no terminal
    Login { account: Option<String> },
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

    // capturado antes do match destrutivo consumir cli.command
    let positional_account = match &cli.command {
        Sub::Account {
            action:
                AccountCmd::Connect { account }
                | AccountCmd::Disconnect { account }
                | AccountCmd::Logout { account },
        } => account.clone(),
        _ => None,
    };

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
        Sub::Account { action } => match action {
            AccountCmd::List => (Command::ListAccounts, output::Kind::Accounts),
            AccountCmd::Add {
                platform,
                label,
                tg_api_id,
                tg_api_hash,
            } => (
                Command::AddAccount {
                    platform,
                    label,
                    tg_api_id,
                    tg_api_hash,
                },
                output::Kind::Raw,
            ),
            AccountCmd::Remove { account } => (
                Command::RemoveAccount { target: account },
                output::Kind::Raw,
            ),
            AccountCmd::Default { account } => (
                Command::SetDefaultAccount { target: account },
                output::Kind::Raw,
            ),
            AccountCmd::Rename { account, label } => (
                Command::RenameAccount {
                    target: account,
                    label,
                },
                output::Kind::Raw,
            ),
            AccountCmd::Connect { .. } => (Command::ConnectAccount, output::Kind::Raw),
            AccountCmd::Disconnect { .. } => (Command::DisconnectAccount, output::Kind::Raw),
            AccountCmd::Logout { .. } => (Command::LogoutAccount, output::Kind::Raw),
            AccountCmd::Login { account: acct } => {
                return login_interativo(&socket, acct.or_else(|| cli.account.clone())).await;
            }
        },
        Sub::TgPhone { phone } => (Command::TgAuthPhone { phone }, output::Kind::Raw),
        Sub::TgCode { code } => (Command::TgAuthCode { code }, output::Kind::Raw),
        Sub::Tg2fa { password } => (Command::TgAuthPassword { password }, output::Kind::Raw),
        Sub::TgBot { token } => (Command::TgAuthBot { bot_token: token }, output::Kind::Raw),
        Sub::Forward {
            msg_ids,
            to,
            to_account,
        } => (
            Command::Forward {
                msg_ids,
                from_account: None,
                to_chat: to,
                to_account,
            },
            output::Kind::Raw,
        ),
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
            if cli.all {
                c.set_account(Some("all".into()));
            } else {
                c.set_account(cli.account.clone());
            }
            c.subscribe(chat, events).await?;
            while let Some(ev) = c.next_event().await? {
                println!("{ev}");
            }
            return Ok(());
        }
    };

    let mut client = ControlClient::connect(&socket).await?;
    // subcomandos Connect/Disconnect/Logout aceitam a conta posicional;
    // a flag global -a tem precedência
    let effective = cli.account.clone().or(positional_account);
    let effective = if cli.all {
        Some("all".into())
    } else {
        effective
    };
    client.set_account(effective);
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

/// Login interativo no terminal: QR para WhatsApp/Telegram, ou fluxo
/// telefone → código → senha 2FA para Telegram. Lê do stdin — adequado
/// a operadores humanos; scripts devem usar tg-phone/tg-code/tg-2fa/tg-bot.
async fn login_interativo(socket: &std::path::Path, account: Option<String>) -> Result<()> {
    use std::io::Write as _;

    let mut client = ControlClient::connect(socket).await?;
    client.set_account(account.clone());
    // descobre a plataforma da conta
    let accounts = client.call(Command::ListAccounts).await?;
    let target = {
        let arr = accounts
            .as_array()
            .ok_or_else(|| anyhow::anyhow!("resposta inválida de list_accounts"))?;
        match account.as_deref() {
            Some(n) => arr
                .iter()
                .find(|a| {
                    a["id"].as_str() == Some(n)
                        || a["label"]
                            .as_str()
                            .is_some_and(|l| l.eq_ignore_ascii_case(n))
                })
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("conta não encontrada: {n}"))?,
            None => arr
                .iter()
                .find(|a| a["default"].as_bool() == Some(true))
                .or_else(|| arr.first())
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("nenhuma conta registrada — use account add"))?,
        }
    };
    let platform = target["platform"].as_str().unwrap_or("whatsapp");
    let label = target["label"].as_str().unwrap_or("?");

    client
        .call(Command::ConnectAccount)
        .await
        .map_err(|e| anyhow::anyhow!("conectar: {e}"))?;
    eprintln!("[{label}] conectando — aguarde o QR ou siga as instruções");

    if platform == "whatsapp" {
        eprintln!("O QR de pareamento aparece no stderr do daemon. Escaneie em WhatsApp → Aparelhos conectados.");
        return Ok(());
    }

    // telegram: escolha do modo
    eprint!("Login Telegram — [q]r code, [t]elefone+código ou [b]ot token? ");
    std::io::stderr().flush()?;
    let mut mode = String::new();
    std::io::stdin().read_line(&mut mode)?;
    match mode.trim() {
        "q" | "qr" => {
            let r = client.call(Command::TgAuthQr).await?;
            let url = r["qr"].as_str().unwrap_or_default();
            eprintln!(
                "\nEscaneie em Telegram → Dispositivos → Conectar por QR:\n{}\n{}",
                render_qr_cli(url),
                url
            );
            eprintln!("Aguardando confirmação no telefone…");
        }
        "b" | "bot" => {
            eprint!("Bot token: ");
            std::io::stderr().flush()?;
            let mut tok = String::new();
            std::io::stdin().read_line(&mut tok)?;
            let r = client
                .call(Command::TgAuthBot {
                    bot_token: tok.trim().to_string(),
                })
                .await?;
            eprintln!("{}", serde_json::to_string_pretty(&r)?);
        }
        _ => {
            eprint!("Telefone com DDI (+5511…): ");
            std::io::stderr().flush()?;
            let mut phone = String::new();
            std::io::stdin().read_line(&mut phone)?;
            client
                .call(Command::TgAuthPhone {
                    phone: phone.trim().to_string(),
                })
                .await?;
            eprint!("Código recebido: ");
            std::io::stderr().flush()?;
            let mut code = String::new();
            std::io::stdin().read_line(&mut code)?;
            let r = client
                .call(Command::TgAuthCode {
                    code: code.trim().to_string(),
                })
                .await?;
            if r["status"].as_str() == Some("tg_awaiting_password") {
                eprint!("Senha 2FA (nuvem): ");
                std::io::stderr().flush()?;
                let mut pass = String::new();
                std::io::stdin().read_line(&mut pass)?;
                let r2 = client
                    .call(Command::TgAuthPassword {
                        password: pass.trim().to_string(),
                    })
                    .await?;
                eprintln!("{}", serde_json::to_string_pretty(&r2)?);
            } else {
                eprintln!("{}", serde_json::to_string_pretty(&r)?);
            }
        }
    }
    Ok(())
}

fn render_qr_cli(code: &str) -> String {
    qrcode::QrCode::new(code.as_bytes()).map_or_else(
        |_| code.to_string(),
        |q| {
            q.render::<qrcode::render::unicode::Dense1x2>()
                .quiet_zone(true)
                .build()
        },
    )
}
