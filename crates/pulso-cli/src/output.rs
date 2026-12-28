//! Formatação da saída (texto humano ou JSON).

use serde_json::Value;

#[derive(Clone, Copy)]
pub enum Kind {
    Raw,
    Status,
    Chats,
    Messages,
    Lines,
}

pub fn print(data: &Value, kind: Kind, json: bool) {
    if json {
        println!("{data}");
        return;
    }
    match kind {
        Kind::Raw => {
            if let Some(id) = data.get("id").and_then(Value::as_str) {
                println!("{id}");
            } else if !data.is_null() {
                println!("{data}");
            }
        }
        Kind::Status => {
            let get = |k: &str| data.get(k).and_then(Value::as_str).unwrap_or("-");
            let flag = |k: &str| data.get(k).and_then(Value::as_bool).unwrap_or(false);
            println!("pareado:   {}", if flag("paired") { "sim" } else { "não" });
            println!(
                "conectado: {}",
                if flag("connected") { "sim" } else { "não" }
            );
            println!("jid:       {}", get("jid"));
            println!("nome:      {}", get("push_name"));
        }
        Kind::Chats => {
            for c in data.as_array().into_iter().flatten() {
                let jid = c.get("jid").and_then(Value::as_str).unwrap_or("");
                let name = c.get("name").and_then(Value::as_str).unwrap_or("");
                let unread = c.get("unread").and_then(Value::as_u64).unwrap_or(0);
                println!("{jid}\t{unread}\t{name}");
            }
        }
        Kind::Messages => {
            for m in data.as_array().into_iter().flatten() {
                let ts = m.get("ts").and_then(Value::as_i64).unwrap_or(0);
                let id = m.get("msg_id").and_then(Value::as_str).unwrap_or("");
                let who = if m.get("from_me").and_then(Value::as_bool).unwrap_or(false) {
                    "eu"
                } else {
                    m.get("sender").and_then(Value::as_str).unwrap_or("?")
                };
                let kind = m.get("kind").and_then(Value::as_str).unwrap_or("");
                let body = m.get("body").and_then(Value::as_str).unwrap_or("");
                println!("{ts}\t{id}\t{who}\t[{kind}] {body}");
            }
        }
        Kind::Lines => {
            for l in data.as_array().into_iter().flatten() {
                if let Some(s) = l.as_str() {
                    println!("{s}");
                }
            }
        }
    }
}
