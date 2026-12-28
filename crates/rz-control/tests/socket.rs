#![allow(clippy::expect_used, clippy::unwrap_used)]
//! Teste de integração: servidor ↔ cliente sobre Unix socket real.

use std::sync::Arc;

use rz_client::Client;
use rz_control::{Command, ControlClient, ControlServer};
use rz_store::Store;

fn tmp_sock(name: &str) -> std::path::PathBuf {
    std::env::temp_dir().join(format!("rzc-{name}-{}.sock", std::process::id()))
}

#[tokio::test]
async fn status_e_listas_vazias() {
    let store = Arc::new(Store::open_memory().expect("store"));
    let client = Client::new(store).expect("client");
    let sock = tmp_sock("status");
    let _task = ControlServer::new(&sock).spawn(client).expect("spawn");

    let mut c = ControlClient::connect(&sock).await.expect("connect");
    let st = c.call(Command::Status).await.expect("status");
    assert_eq!(st["paired"], false);
    assert_eq!(st["connected"], false);

    let chats = c
        .call(Command::ListChats {
            limit: None,
            unread: false,
            filter: None,
        })
        .await
        .expect("chats");
    assert_eq!(chats, serde_json::json!([]));

    // shutdown é recusado fora do daemon
    assert!(c.call(Command::Shutdown).await.is_err());
    // jid inválido vira erro, não panic
    assert!(c
        .call(Command::SendText {
            to: "@@".into(),
            text: "x".into(),
            reply_to: None
        })
        .await
        .is_err());
    // diagnósticos: mensagem inexistente vira erro, não panic
    assert!(c
        .call(Command::DebugDownload {
            msg_id: "nao-existe".into()
        })
        .await
        .is_err());
    let _ = std::fs::remove_file(&sock);
}

#[tokio::test]
async fn comando_desconhecido_e_json_invalido_respondem_erro() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let store = Arc::new(Store::open_memory().expect("store"));
    let client = Client::new(store).expect("client");
    let sock = tmp_sock("bad");
    let _task = ControlServer::new(&sock).spawn(client).expect("spawn");

    let stream = tokio::net::UnixStream::connect(&sock)
        .await
        .expect("connect");
    let (r, mut w) = stream.into_split();
    let mut lines = BufReader::new(r).lines();
    w.write_all(b"{\"cmd\":\"nao_existe\"}\nsend 123 oi\n")
        .await
        .expect("write");
    for _ in 0..2 {
        let line = lines.next_line().await.expect("io").expect("linha");
        let v: serde_json::Value = serde_json::from_str(&line).expect("json");
        assert_eq!(v["ok"], false);
    }
    let _ = std::fs::remove_file(&sock);
}

#[tokio::test]
async fn segundo_servidor_no_mesmo_socket_recusa() {
    let store = Arc::new(Store::open_memory().expect("store"));
    let client = Client::new(store).expect("client");
    let sock = tmp_sock("dup");
    let _task = ControlServer::new(&sock)
        .spawn(client.clone())
        .expect("spawn");
    let second = ControlServer::new(&sock).spawn(client);
    assert!(matches!(second, Err(e) if e.kind() == std::io::ErrorKind::AddrInUse));
    let _ = std::fs::remove_file(&sock);
}
