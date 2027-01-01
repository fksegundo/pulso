//! Formatação da saída (texto humano ou JSON).

use serde_json::Value;

#[derive(Clone, Copy)]
pub enum Kind {
    Raw,
    Status,
    Chats,
    Messages,
    Lines,
    Accounts,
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
        Kind::Status | Kind::Accounts => {
            for a in data
                .get("accounts")
                .or(Some(data))
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                let id = a.get("id").and_then(Value::as_str).unwrap_or("");
                let label = a.get("label").and_then(Value::as_str).unwrap_or("");
                let platform = a.get("platform").and_then(Value::as_str).unwrap_or("");
                let state = a.get("state").and_then(Value::as_str).unwrap_or("");
                let badge = match platform {
                    "telegram" => "TG",
                    _ => "WA",
                };
                let default = if a.get("default").and_then(Value::as_bool).unwrap_or(false) {
                    " *"
                } else {
                    ""
                };
                println!("{id}\t[{badge}]\t{state}\t{label}{default}");
            }
        }
        Kind::Chats => {
            for c in data.as_array().into_iter().flatten() {
                let id = c
                    .get("id")
                    .or_else(|| c.get("jid"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let name = c.get("name").and_then(Value::as_str).unwrap_or("");
                let unread = c.get("unread").and_then(Value::as_u64).unwrap_or(0);
                let badge = match c.get("platform").and_then(Value::as_str) {
                    Some("telegram") => "TG",
                    Some(_) => "WA",
                    None => "",
                };
                let label = c.get("account_label").and_then(Value::as_str).unwrap_or("");
                let origin = if badge.is_empty() {
                    String::new()
                } else {
                    format!("[{badge}·{label}]\t")
                };
                println!("{origin}{id}\t{unread}\t{name}");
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
                let kind = m
                    .get("kind")
                    .or_else(|| m.get("type"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let body = m.get("body").and_then(Value::as_str).unwrap_or("");
                let acct = m.get("account").and_then(Value::as_str).unwrap_or("");
                let prefix = if acct.is_empty() {
                    String::new()
                } else {
                    format!("{acct}\t")
                };
                println!("{prefix}{ts}\t{id}\t{who}\t[{kind}] {body}");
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
