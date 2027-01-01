//! Ícone na bandeja do sistema (StatusNotifierItem / DBus via `ksni`).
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
    icon_argb: Vec<u8>,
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
        vec![ksni::Icon {
            width: 32,
            height: 32,
            data: self.icon_argb.clone(),
        }]
    }

    fn activate(&mut self, _x: i32, _y: i32, _xdg_token: Option<String>) {
        let _ = self.tx.send(TrayCommand::Show);
    }

    fn menu(&self) -> Vec<ksni::MenuItem<Self>> {
        use ksni::menu::StandardItem;
        let open_label = match self.lang {
            1 => "Open Pulso",
            2 => "Abrir Pulso",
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
        icon_argb: build_pulso_icon_argb32(),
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

/// Gera ícone 32×32 ARGB32 (big-endian) com o emblema roxo/ciano do Pulso.
fn build_pulso_icon_argb32() -> Vec<u8> {
    const W: i32 = 32;
    let mut data = vec![0u8; (W * W * 4) as usize];
    let put = |buf: &mut [u8], x: i32, y: i32, a: u8, r: u8, g: u8, b: u8| {
        if (0..W).contains(&x) && (0..W).contains(&y) {
            let idx = ((y * W + x) * 4) as usize;
            buf[idx] = a;
            buf[idx + 1] = r;
            buf[idx + 2] = g;
            buf[idx + 3] = b;
        }
    };
    // Fundo circular roxo Dracula (#bd93f9 -> #635399)
    for y in 0..W {
        for x in 0..W {
            let dx = x as f32 - 15.5;
            let dy = y as f32 - 15.5;
            let dist = (dx * dx + dy * dy).sqrt();
            if dist <= 14.5 {
                let t = (y as f32 / 31.0).clamp(0.0, 1.0);
                let r = (189.0 * (1.0 - t) + 105.0 * t) as u8;
                let g = (147.0 * (1.0 - t) + 84.0 * t) as u8;
                let b = (249.0 * (1.0 - t) + 184.0 * t) as u8;
                put(&mut data, x, y, 255, r, g, b);
            }
        }
    }
    // Linha de pulso estilizada em escuro + ciano (#191a21 / #8be9fd)
    let pts: [(i32, i32); 7] = [
        (5, 16),
        (10, 16),
        (13, 9),
        (17, 23),
        (20, 13),
        (22, 16),
        (27, 16),
    ];
    for seg in pts.windows(2) {
        let (x0, y0) = seg[0];
        let (x1, y1) = seg[1];
        let steps = (x1 - x0).abs().max((y1 - y0).abs()).max(1);
        for s in 0..=steps {
            let x = x0 + (x1 - x0) * s / steps;
            let y = y0 + (y1 - y0) * s / steps;
            for oy in -1i32..=1 {
                for ox in -1i32..=1 {
                    if ox.abs() + oy.abs() <= 1 {
                        put(&mut data, x + ox, y + oy, 255, 0x19, 0x1a, 0x21);
                    }
                }
            }
        }
    }
    data
}
