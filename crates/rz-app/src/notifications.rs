//! Notificações desktop com suporte a clique no KDE Plasma (X11/Wayland) e Windows.
//!
//! No Linux (Freedesktop `org.freedesktop.Notifications`), o clique na notificação
//! só dispara `ActionInvoked("default")` se declararmos `.action("default", ...)`
//! e mantivermos uma thread ouvindo `handle.wait_for_action(...)`. Também enviamos
//! `Hint::DesktopEntry("pulso")` para o compositor associar a janela do aplicativo.

use std::sync::mpsc::Sender;

/// Destino de uma notificação clicada pelo usuário.
#[derive(Clone, Debug)]
pub struct NotificationTarget {
    pub account: String,
    pub chat_jid: String,
    pub msg_id: String,
}

/// Dispara notificação desktop e envia `NotificationTarget` pelo canal `click_tx`
/// quando o usuário clica na notificação.
pub fn show_message_notification(
    summary: &str,
    body: &str,
    target: NotificationTarget,
    click_tx: Sender<NotificationTarget>,
) {
    let summary = summary.to_string();
    let body = body.to_string();

    #[cfg(target_os = "linux")]
    {
        std::thread::spawn(move || {
            let mut notif = notify_rust::Notification::new();
            notif
                .appname("Pulso")
                .summary(&summary)
                .body(&body)
                .icon("pulso")
                .action("default", "Abrir conversa")
                .hint(notify_rust::Hint::DesktopEntry("pulso".into()))
                .hint(notify_rust::Hint::Category("im.received".into()));
            if let Ok(handle) = notif.show() {
                handle.wait_for_action(|action| {
                    if action == "default" || action == "open" {
                        let _ = click_tx.send(target);
                    }
                });
            }
        });
    }

    #[cfg(not(target_os = "linux"))]
    {
        let _ = click_tx;
        let _ = target;
        std::thread::spawn(move || {
            let _ = notify_rust::Notification::new()
                .appname("Pulso")
                .summary(&summary)
                .body(&body)
                .show();
        });
    }
}
