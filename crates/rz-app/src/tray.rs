//! Ícone na bandeja do sistema (`StatusNotifierItem` / `DBus` via `ksni`).
//! Permite fechar a janela para o segundo plano mantendo a sincronização e
//! notificações ativas, com menu para reabrir ou sair completamente.

use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc::Sender,
    Arc,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayCommand {
    Show,
    Quit,
}

#[derive(Clone)]
pub struct TrayHandle {
    handle: Option<Arc<ksni::blocking::Handle<PulsoTray>>>,
    active: Arc<AtomicBool>,
}

impl TrayHandle {
    /// Indica se o ícone na bandeja foi registrado com sucesso no ambiente atual.
    pub fn is_active(&self) -> bool {
        self.active.load(Ordering::Relaxed)
    }

    /// Atualiza contador de não lidas no título/tooltip da bandeja.
    pub fn set_unread(&self, unread: i32) {
        if let Some(h) = &self.handle {
            h.update(move |tray| {
                tray.unread = unread.max(0);
            });
        }
    }

    /// Atualiza idioma dos itens de menu da bandeja (0 = PT, 1 = EN, 2 = ES).
    pub fn set_language(&self, lang: i32) {
        if let Some(h) = &self.handle {
            h.update(move |tray| {
                tray.lang = lang.clamp(0, 2);
            });
        }
    }
}

struct PulsoTray {
    tx: Sender<TrayCommand>,
    unread: i32,
    lang: i32,
}

impl ksni::Tray for PulsoTray {
    fn id(&self) -> String {
        "pulso".into()
    }

    fn title(&self) -> String {
        if self.unread > 0 {
            format!("Pulso ({})", self.unread)
        } else {
            "Pulso".into()
        }
    }

    fn icon_pixmap(&self) -> Vec<ksni::Icon> {
        vec![
            ksni::Icon {
                width: 32,
                height: 32,
                data: include_bytes!("../assets/tray-icon-32.argb").to_vec(),
            },
            ksni::Icon {
                width: 64,
                height: 64,
                data: include_bytes!("../assets/tray-icon-64.argb").to_vec(),
            },
        ]
    }

    fn activate(&mut self, _x: i32, _y: i32, _xdg_token: Option<String>) {
        let _ = self.tx.send(TrayCommand::Show);
    }

    fn menu(&self) -> Vec<ksni::MenuItem<Self>> {
        use ksni::menu::StandardItem;
        let open_label = match self.lang {
            1 => "Open Pulso",
            _ => "Abrir Pulso",
        };
        let quit_label = match self.lang {
            1 => "Quit",
            2 => "Salir",
            _ => "Sair",
        };
        vec![
            StandardItem {
                label: open_label.into(),
                activate: Box::new(|this: &mut Self, _| {
                    let _ = this.tx.send(TrayCommand::Show);
                }),
                ..Default::default()
            }
            .into(),
            ksni::MenuItem::Separator,
            StandardItem {
                label: quit_label.into(),
                activate: Box::new(|this: &mut Self, _| {
                    let _ = this.tx.send(TrayCommand::Quit);
                }),
                ..Default::default()
            }
            .into(),
        ]
    }
}

/// Inicia o serviço da bandeja em segundo plano. Em ambientes sem DBus/SNI,
/// degrada silenciosamente e `is_active()` retorna `false`.
pub fn spawn(tx: Sender<TrayCommand>, lang: i32) -> TrayHandle {
    use ksni::blocking::TrayMethods;
    let tray = PulsoTray {
        tx,
        unread: 0,
        lang: lang.clamp(0, 2),
    };
    match tray.spawn() {
        Ok(handle) => TrayHandle {
            handle: Some(Arc::new(handle)),
            active: Arc::new(AtomicBool::new(true)),
        },
        Err(e) => {
            tracing::warn!("bandeja do sistema indisponível: {e}");
            TrayHandle {
                handle: None,
                active: Arc::new(AtomicBool::new(false)),
            }
        }
    }
}
