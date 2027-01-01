//! Ícone na bandeja do sistema:
//! - Linux: `StatusNotifierItem` / `DBus` via `ksni` (KDE Plasma, GNOME, etc.).
//! - Windows: bandeja nativa via `tray-icon` + `muda`.
//! - Outros ambientes: degrada silenciosamente (`is_active() == false`).

use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc::Sender,
    Arc,
};

#[cfg_attr(not(any(target_os = "linux", windows)), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayCommand {
    Show,
    Quit,
}

#[cfg(target_os = "linux")]
#[derive(Clone)]
pub struct TrayHandle {
    handle: Option<Arc<ksni::blocking::Handle<PulsoTray>>>,
    active: Arc<AtomicBool>,
}

#[cfg(not(target_os = "linux"))]
#[derive(Clone)]
pub struct TrayHandle {
    active: Arc<AtomicBool>,
}

impl TrayHandle {
    /// Indica se o ícone na bandeja foi registrado com sucesso no ambiente atual.
    pub fn is_active(&self) -> bool {
        self.active.load(Ordering::Relaxed)
    }

    /// Atualiza contador de não lidas no título/tooltip da bandeja.
    pub fn set_unread(&self, unread: i32) {
        #[cfg(target_os = "linux")]
        if let Some(h) = &self.handle {
            h.update(move |tray| {
                tray.unread = unread.max(0);
            });
        }
        #[cfg(not(target_os = "linux"))]
        let _ = unread;
    }

    /// Atualiza idioma dos itens de menu da bandeja (0 = PT, 1 = EN, 2 = ES).
    pub fn set_language(&self, lang: i32) {
        #[cfg(target_os = "linux")]
        if let Some(h) = &self.handle {
            h.update(move |tray| {
                tray.lang = lang.clamp(0, 2);
            });
        }
        #[cfg(not(target_os = "linux"))]
        let _ = lang;
    }
}

#[cfg(target_os = "linux")]
struct PulsoTray {
    tx: Sender<TrayCommand>,
    unread: i32,
    lang: i32,
}

#[cfg(target_os = "linux")]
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

/// Inicia o serviço da bandeja em segundo plano.
#[cfg(target_os = "linux")]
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

/// Bandeja nativa no Windows via `tray-icon` + `muda`.
#[cfg(windows)]
pub fn spawn(tx: Sender<TrayCommand>, lang: i32) -> TrayHandle {
    use muda::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
    use tray_icon::{TrayIconBuilder, TrayIconEvent};

    let open_label = if lang == 1 {
        "Open Pulso"
    } else {
        "Abrir Pulso"
    };
    let quit_label = match lang {
        1 => "Quit",
        2 => "Salir",
        _ => "Sair",
    };

    // Converte ARGB 32x32 em RGBA 32x32 para tray-icon
    let argb = include_bytes!("../assets/tray-icon-32.argb");
    let mut rgba = Vec::with_capacity(argb.len());
    for px in argb.chunks_exact(4) {
        rgba.extend_from_slice(&[px[1], px[2], px[3], px[0]]);
    }
    let Ok(icon) = tray_icon::Icon::from_rgba(rgba, 32, 32) else {
        return TrayHandle {
            active: Arc::new(AtomicBool::new(false)),
        };
    };

    let menu = Menu::new();
    let item_open = MenuItem::new(open_label, true, None);
    let item_quit = MenuItem::new(quit_label, true, None);
    let open_id = item_open.id().clone();
    let quit_id = item_quit.id().clone();
    let _ = menu.append(&item_open);
    let _ = menu.append(&PredefinedMenuItem::separator());
    let _ = menu.append(&item_quit);

    let builder = TrayIconBuilder::new()
        .with_tooltip("Pulso")
        .with_icon(icon)
        .with_menu(Box::new(menu));
    let Ok(tray) = builder.build() else {
        return TrayHandle {
            active: Arc::new(AtomicBool::new(false)),
        };
    };

    // Mantém o TrayIcon vivo pelo tempo de vida do processo e despacha cliques
    std::mem::forget(tray);
    let tx_click = tx.clone();
    std::thread::spawn(move || {
        let menu_rx = MenuEvent::receiver();
        let icon_rx = TrayIconEvent::receiver();
        loop {
            while let Ok(ev) = menu_rx.try_recv() {
                if ev.id == open_id {
                    let _ = tx.send(TrayCommand::Show);
                } else if ev.id == quit_id {
                    let _ = tx.send(TrayCommand::Quit);
                }
            }
            while let Ok(ev) = icon_rx.try_recv() {
                if matches!(
                    ev,
                    TrayIconEvent::DoubleClick { .. } | TrayIconEvent::Click { .. }
                ) {
                    let _ = tx_click.send(TrayCommand::Show);
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(80));
        }
    });

    TrayHandle {
        active: Arc::new(AtomicBool::new(true)),
    }
}

#[cfg(not(any(target_os = "linux", windows)))]
pub fn spawn(_tx: Sender<TrayCommand>, _lang: i32) -> TrayHandle {
    TrayHandle {
        active: Arc::new(AtomicBool::new(false)),
    }
}
