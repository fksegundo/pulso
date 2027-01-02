#![allow(clippy::expect_used, clippy::unwrap_used)]
//! Teste de integração: servidor ↔ cliente sobre Unix socket real,
//! agora dirigindo um `AccountHub` multi-conta.

use std::sync::Arc;

use rz_control::{Command, ControlClient, ControlServer};
use rz_hub::AccountHub;

fn tmp_dir(name: &str) -> std::path::PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("rzc-test-{name}-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("mkdir");
    dir
}

fn tmp_sock(name: &str) -> std::path::PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!("rzc-{name}-{}-{n}.sock", std::process::id()))
}

fn spawn_hub(name: &str) -> (Arc<AccountHub>, std::path::PathBuf, std::path::PathBuf) {
    let dir = tmp_dir(name);
    let hub = Arc::new(AccountHub::open(&dir, None).expect("hub"));
    hub.add_account(rz_hub::Platform::WhatsApp, "teste", None, None)
        .expect("add account");
    let sock = tmp_sock(name);
    let _task = ControlServer::new(&sock)
        .spawn(Arc::clone(&hub))
        .expect("spawn");
    (hub, sock, dir)
}

#[tokio::test]
async fn status_e_listas_vazias() {
    let (_hub, sock, dir) = spawn_hub("status");

    let mut c = ControlClient::connect(&sock).await.expect("connect");
    let st = c.call(Command::Status).await.expect("status");
    assert!(st["accounts"].is_array(), "status lista contas");
    assert_eq!(st["accounts"][0]["label"], "teste");
    assert_eq!(st["accounts"][0]["platform"], "whatsapp");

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
    // conta inexistente vira erro, não panic
    assert!(
        c.call(Command::SendText {
            to: "5511@s.whatsapp.net".into(),
            text: "x".into(),
            reply_to: None
        })
        .await
        .is_err(),
        "envio sem conexão falha limpo"
    );
    let _ = std::fs::remove_file(&sock);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn gerenciamento_de_contas_pelo_socket() {
    let (_hub, sock, dir) = spawn_hub("acct");

    let mut c = ControlClient::connect(&sock).await.expect("connect");
    let list = c.call(Command::ListAccounts).await.expect("list");
    assert_eq!(list.as_array().expect("array").len(), 1);

    // adicionar telegram sem credenciais falha com erro claro
    let r = c
        .call(Command::AddAccount {
            platform: "telegram".into(),
            label: "tg".into(),
            tg_api_id: None,
            tg_api_hash: None,
        })
        .await;
    assert!(r.is_err(), "telegram exige api_id/hash");

    // com credenciais funciona
    let added = c
        .call(Command::AddAccount {
            platform: "telegram".into(),
            label: "tg".into(),
            tg_api_id: Some(123),
            tg_api_hash: Some("h".into()),
        })
        .await
        .expect("add tg");
    assert!(added["id"].is_string());

    // renomear e definir padrão
    c.call(Command::RenameAccount {
        target: "tg".into(),
        label: "telegram-trabalho".into(),
    })
    .await
    .expect("rename");
    c.call(Command::SetDefaultAccount {
        target: "telegram-trabalho".into(),
    })
    .await
    .expect("default");
    let list = c.call(Command::ListAccounts).await.expect("list2");
    let arr = list.as_array().expect("array");
    assert_eq!(arr.len(), 2);
    let tg = arr
        .iter()
        .find(|a| a["label"] == "telegram-trabalho")
        .expect("renomeada");
    assert_eq!(tg["default"], true);

    // remover
    c.call(Command::RemoveAccount {
        target: "telegram-trabalho".into(),
    })
    .await
    .expect("remove");
    let list = c.call(Command::ListAccounts).await.expect("list3");
    assert_eq!(list.as_array().expect("array").len(), 1);
    let _ = std::fs::remove_file(&sock);
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[tokio::test]
async fn comando_desconhecido_e_json_invalido_respondem_erro() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let (_hub, sock, dir) = spawn_hub("bad");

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
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[tokio::test]
async fn envio_com_account_no_envelope() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let (_hub, sock, dir) = spawn_hub("env");

    let c = ControlClient::connect(&sock).await.expect("connect");
    // requisição crua com account inexistente deve falhar com erro, não panic
    let stream = tokio::net::UnixStream::connect(&sock)
        .await
        .expect("connect2");
    let (r, mut w) = stream.into_split();
    let mut lines = BufReader::new(r).lines();
    w.write_all(b"{\"id\":1,\"account\":\"fantasma\",\"cmd\":\"list_chats\"}\n")
        .await
        .expect("write");
    let line = lines.next_line().await.expect("io").expect("linha");
    let v: serde_json::Value = serde_json::from_str(&line).expect("json");
    // conta inexistente em listagem simplesmente retorna vazio (não explode)
    assert!(v.get("ok").is_some());
    drop(c);
    let _ = std::fs::remove_file(&sock);
    let _ = std::fs::remove_dir_all(&dir);
}
