//! CLI de teste: pareia um dispositivo novo via QR ou reconecta com sessão
//! salva, e imprime eventos e mensagens recebidas.
//!
//! Uso:
//!   cargo run -p rz-client --example pair -- /caminho/para/rustzap.db
//!   cargo run -p rz-client --example pair -- db.sqlite --send 5511NNNNN "texto"
//!   cargo run -p rz-client --example pair -- db.sqlite --listen

// exemplo de desenvolvimento — falhar com panic é o comportamento certo
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::PathBuf;
use std::sync::Arc;

use rz_client::{send_text, Client, Event};

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info,rz_client=debug".into()),
        )
        .init();

    let args: Vec<String> = std::env::args().collect();
    let db_path = args
        .get(1)
        .map_or_else(|| "rustzap-test.db".into(), Clone::clone);
    let store = Arc::new(rz_store::Store::open(&PathBuf::from(&db_path)).expect("abrir sqlite"));
    let media_dir = PathBuf::from(&db_path)
        .parent()
        .map_or_else(|| PathBuf::from("media"), |d| d.join("media"));
    let client = Client::new(store, media_dir).expect("cliente");

    let mut events = client.events();
    let paired = client.is_paired();

    tokio::spawn(async move {
        while let Ok(event) = events.recv().await {
            match event {
                Event::QrCode(code) => {
                    println!("=== NOVO QR DISPONÍVEL em /tmp/rustzap-qr.html ===");
                    save_qr_files(&code);
                }
                Event::PairSuccess { jid } => println!(">>> PAREADO COM SUCESSO: {jid}"),
                Event::PairError(e) => println!(">>> ERRO DE PAREAMENTO: {e}"),
                Event::Connected => println!(">>> CONECTADO"),
                Event::Disconnected { reason } => println!(">>> DESCONECTADO: {reason}"),
                Event::LoggedOut => println!(">>> SESSÃO REVOGADA (logout)"),
                Event::Message(msg) => {
                    println!(
                        ">>> MENSAGEM de {} em {} [{}]: {:?}",
                        msg.sender,
                        msg.chat,
                        msg.content_type,
                        msg.text.as_deref().unwrap_or("<mídia/outro>")
                    );
                }
                Event::Undecryptable(info) => {
                    println!(
                        ">>> NÃO DESCRIPTOGRÁVEL de {}: {}",
                        info.sender, info.reason
                    );
                }
                Event::Receipt {
                    chat,
                    id,
                    receipt_type,
                } => {
                    println!(">>> recibo {receipt_type} {id} em {chat}");
                }
                Event::Presence {
                    chat,
                    sender,
                    state,
                } => {
                    println!(">>> presença {state} de {sender} em {chat}");
                }
                Event::StreamError(e) => println!(">>> STREAM ERROR: {e}"),
                Event::OfflineSyncPreview {
                    total, messages, ..
                } => {
                    println!(">>> sync offline: {messages}/{total} mensagens chegando");
                }
                Event::OfflineSyncCompleted { count } => {
                    println!(">>> sync offline concluída ({count})");
                }
                Event::MessageRevoked { chat, msg_id } => {
                    println!(">>> REVOGADA em {chat}: {msg_id}");
                }
                Event::MessageEdited {
                    chat,
                    msg_id,
                    new_body,
                } => println!(">>> EDITADA em {chat}: {msg_id} → {new_body}"),
                Event::Reaction {
                    chat,
                    target_msg_id,
                    sender,
                    emoji,
                } => println!(">>> REAÇÃO {emoji} de {sender} em {target_msg_id} ({chat})"),
                Event::RetryRequest {
                    chat, id, count, ..
                } => {
                    println!(">>> retry pedido por {chat} para {id} (x{count})");
                }
                Event::MediaReady { id, path, .. } => {
                    println!(">>> mídia baixada {id}: {path}");
                }
                Event::HistorySyncProgress { chunk, total } => {
                    println!(">>> history sync {chunk}/{total}");
                }
                other => println!(">>> evento: {:?}", std::mem::discriminant(&other)),
            }
        }
    });

    println!("conectando… (pareado: {paired})");
    client.connect().await.expect("conectar");

    // modo --send: espera login e manda mensagem
    if args.len() >= 5 && args[2] == "--send" {
        let target = format!("{}@s.whatsapp.net", args[3]);
        let text = args[4].clone();
        let jid = target.parse().expect("jid");
        // espera o login acontecer
        for _ in 0..60 {
            if client.is_logged_in() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        }
        if client.is_logged_in() {
            match send_text(&client, &jid, &text).await {
                Ok(id) => println!(">>> ENVIADA id={id}"),
                Err(e) => println!(">>> FALHA AO ENVIAR: {e}"),
            }
        } else {
            println!(">>> não logou a tempo");
        }
        tokio::time::sleep(std::time::Duration::from_secs(3)).await;
        return;
    }

    // modo interativo: comandos por stdin, um por linha:
    //   send <numero> <texto…>   — envia mensagem de texto
    //   grupo <jid-do-grupo> <texto…> — envia para grupo
    //   status                   — estado da conexão
    println!("comandos: send <numero> <texto> | status");
    let (cmd_tx, mut cmd_rx) = tokio::sync::mpsc::channel::<String>(8);
    std::thread::spawn(move || {
        use std::io::BufRead;
        let stdin = std::io::stdin();
        for line in stdin.lock().lines() {
            let Ok(line) = line else { break };
            if cmd_tx.blocking_send(line).is_err() {
                break;
            }
        }
    });
    while let Some(line) = cmd_rx.recv().await {
        let line = line.trim().to_string();
        if line.is_empty() {
            continue;
        }
        if line == "status" {
            println!(
                ">>> pareado={} logado={}",
                client.is_paired(),
                client.is_logged_in()
            );
            continue;
        }
        if let Some(rest) = line.strip_prefix("send ") {
            let mut parts = rest.splitn(2, ' ');
            let (Some(number), Some(text)) = (parts.next(), parts.next()) else {
                println!(">>> uso: send <numero> <texto>");
                continue;
            };
            let target = if number.contains('@') {
                number.to_string()
            } else {
                format!("{number}@s.whatsapp.net")
            };
            let jid = match target.parse() {
                Ok(j) => j,
                Err(e) => {
                    println!(">>> jid inválido: {e}");
                    continue;
                }
            };
            match send_text(&client, &jid, text).await {
                Ok(id) => println!(">>> ENVIADA id={id}"),
                Err(e) => println!(">>> FALHA AO ENVIAR: {e}"),
            }
            continue;
        }
        println!(">>> comando desconhecido: {line}");
    }
}

/// Grava o QR como SVG + uma página HTML que recarrega sozinha (os refs
/// expiram a cada ~20s e o servidor emite novos).
fn save_qr_files(data: &str) {
    use qrcode::QrCode;
    if let Ok(code) = QrCode::new(data) {
        let svg = code
            .render::<qrcode::render::svg::Color>()
            .min_dimensions(420, 420)
            .build();
        let _ = std::fs::write("/tmp/rustzap-qr.svg", svg);
        let html = r#"<!DOCTYPE html><html><head><meta charset="utf-8">
<title>Rustzap — escaneie no WhatsApp</title>
<meta http-equiv="refresh" content="2">
<style>body{font-family:sans-serif;text-align:center;background:#111;color:#eee;padding:2em}
img{background:#fff;padding:24px;border-radius:12px}</style></head>
<body><h2>Rustzap — Aparelhos conectados → Conectar aparelho</h2>
<img src="rustzap-qr.svg?ts=1" width="420"><p>a página recarrega a cada 2s com o QR mais recente</p>
<script>setInterval(()=>{document.querySelector('img').src='rustzap-qr.svg?ts='+Date.now()},1000)</script>
</body></html>"#;
        let _ = std::fs::write("/tmp/rustzap-qr.html", html);
    }
    println!("(link: {data})");
}

#[allow(dead_code)]
fn render_qr_terminal(data: &str) {
    use qrcode::QrCode;
    match QrCode::new(data) {
        Ok(code) => {
            let image = code
                .render::<qrcode::render::unicode::Dense1x2>()
                .dark_color(qrcode::render::unicode::Dense1x2::Light)
                .light_color(qrcode::render::unicode::Dense1x2::Dark)
                .build();
            println!("{image}");
        }
        Err(e) => println!("(não consegui renderizar o QR: {e})\n{data}"),
    }
}
