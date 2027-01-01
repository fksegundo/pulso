//! Pulso — cliente WhatsApp desktop nativo em Rust + Slint.

mod media_io;
mod settings;
mod tray;
mod updater;

use std::path::PathBuf;
use std::sync::mpsc as std_mpsc;
use std::sync::Arc;

use i_slint_backend_winit::winit::window::ResizeDirection;
use i_slint_backend_winit::WinitWindowAccessor;
use rz_client::{send_read_receipt, send_text, Client, Event};
use rz_store::Store;
use settings::AppSettings;
use slint::{ComponentHandle, ModelRc, SharedString, VecModel};

slint::include_modules!();

#[derive(Clone)]
struct UiChat {
    jid: String,
    name: String,
    preview: String,
    ts: i64,
    unread: i32,
    last_from_me: bool,
    last_status: String,
}

/// Garante ícone e entrada `.desktop` em `~/.local/share` para que o Wayland/KDE
/// exiba o ícone do Pulso na barra de tarefas (casando por `xdg_app_id = "pulso"`).
fn ensure_desktop_integration() {
    let data_home = std::env::var("XDG_DATA_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".into());
            PathBuf::from(home).join(".local/share")
        });
    let icon_dir = data_home.join("icons/hicolor/scalable/apps");
    let app_dir = data_home.join("applications");
    let _ = std::fs::create_dir_all(&icon_dir);
    let _ = std::fs::create_dir_all(&app_dir);

    let icon_path = icon_dir.join("pulso.svg");
    let _ = std::fs::write(&icon_path, include_bytes!("../assets/pulso-icon.svg"));

    let exe = std::env::current_exe()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| "rz-app".into());
    let desktop = format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Name=Pulso\n\
         Comment=Cliente WhatsApp desktop nativo\n\
         Exec={exe}\n\
         Icon={}\n\
         Terminal=false\n\
         Categories=Network;InstantMessaging;\n\
         StartupWMClass=pulso\n",
        icon_path.to_string_lossy()
    );
    let _ = std::fs::write(app_dir.join("pulso.desktop"), desktop);
}

fn db_path() -> PathBuf {
    let dirs = std::env::var("XDG_DATA_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".into());
            PathBuf::from(home).join(".local/share")
        })
        .join("rustzap");
    let _ = std::fs::create_dir_all(&dirs);
    dirs.join("rustzap.db")
}

fn now_ts() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// `tm` local do timestamp — localtime_r é thread-safe ao contrário de
/// localtime, que compartilha buffer estático entre threads
#[allow(unsafe_code)]
fn local_tm(ts: i64) -> libc::tm {
    let t = ts as libc::time_t;
    // SAFETY: libc::tm é POD e será totalmente preenchido por localtime_r.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    // SAFETY: ponteiros válidos e thread-safe (localtime_r).
    unsafe { libc::localtime_r(&t, &mut tm) };
    tm
}

fn same_local_day(a: i64, b: i64) -> bool {
    let (ta, tb) = (local_tm(a), local_tm(b));
    ta.tm_year == tb.tm_year && ta.tm_yday == tb.tm_yday
}

/// horário local "HH:MM" — usado nas bolhas, sempre hora
fn fmt_time(ts: i64) -> String {
    let tm = local_tm(ts);
    format!("{:02}:{:02}", tm.tm_hour, tm.tm_min)
}

/// lista de conversas: hora se hoje, "ontem" se ontem, senão data curta
fn fmt_chat_ts(ts: i64) -> String {
    if ts == 0 {
        return String::new();
    }
    let now = now_ts();
    if same_local_day(ts, now) {
        fmt_time(ts)
    } else if same_local_day(ts, now - 86400) {
        "ontem".into()
    } else {
        let tm = local_tm(ts);
        format!(
            "{:02}/{:02}/{:02}",
            tm.tm_mday,
            tm.tm_mon + 1,
            (tm.tm_year + 1900) % 100
        )
    }
}

/// separador de dia no histórico: "Hoje" / "Ontem" / "dd/mm/aaaa"
fn day_label(ts: i64) -> String {
    let now = now_ts();
    if same_local_day(ts, now) {
        "Hoje".into()
    } else if same_local_day(ts, now - 86400) {
        "Ontem".into()
    } else {
        let tm = local_tm(ts);
        format!(
            "{:02}/{:02}/{:04}",
            tm.tm_mday,
            tm.tm_mon + 1,
            tm.tm_year + 1900
        )
    }
}

/// rótulo em português do tipo de conteúdo; fallback é o kind cru
fn kind_label(kind: &str) -> std::borrow::Cow<'_, str> {
    let label = match kind {
        "image" => "Foto",
        "video" => "Vídeo",
        "audio" => "Áudio",
        "ptt" => "Mensagem de voz",
        "sticker" => "Figurinha",
        "document" => "Documento",
        "poll" => "Enquete",
        "location" => "Localização",
        "contact" => "Contato",
        "revoked" => "Mensagem apagada",
        "gif" => "GIF",
        _ => return std::borrow::Cow::Borrowed(kind),
    };
    std::borrow::Cow::Borrowed(label)
}

/// primeira letra/número do nome em maiúscula, "#" se não houver
fn initial_of(name: &str) -> String {
    name.chars()
        .find(|c| c.is_alphanumeric())
        .map(|c| c.to_uppercase().collect())
        .unwrap_or_else(|| "#".into())
}

/// cor determinística (0..6) para avatares sem foto
fn avatar_color_index(jid: &str) -> i32 {
    let sum: usize = jid.bytes().map(usize::from).sum();
    (sum % 6) as i32
}

/// prévia da lista de conversas: rótulo de mídia com legenda opcional
fn preview_text(kind: &str, body: Option<&str>) -> String {
    let body = body.unwrap_or("").trim();
    if kind == "text" {
        body.to_string()
    } else if kind == "contact" {
        let (name, _) = parse_contact_body(body);
        if name.is_empty() {
            "👤 Contato".into()
        } else {
            format!("👤 {name}")
        }
    } else if kind == "audio" || kind == "ptt" {
        kind_label(kind).into_owned()
    } else {
        let label = kind_label(kind);
        if body.is_empty() {
            label.into_owned()
        } else {
            format!("{label}: {body}")
        }
    }
}

/// Extrai (nome, dígitos do telefone) do corpo estruturado de mensagem de contato.
fn parse_contact_body(body: &str) -> (String, String) {
    if let Some(rest) = body.strip_prefix("CONTACT\n") {
        let mut lines = rest.lines();
        let name = lines.next().unwrap_or("").trim().to_string();
        let phone = lines
            .next()
            .unwrap_or("")
            .chars()
            .filter(|c| c.is_ascii_digit())
            .collect();
        return (name, phone);
    }
    if let Some(rest) = body.strip_prefix("👤 ") {
        return (rest.trim().to_string(), String::new());
    }
    (body.trim().to_string(), String::new())
}

static SEARCH_FILTER: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());
static CHAT_FILTER: std::sync::Mutex<i32> = std::sync::Mutex::new(0);

fn ui_filter() -> String {
    SEARCH_FILTER.lock().unwrap().clone()
}

fn ui_chat_filter() -> i32 {
    *CHAT_FILTER.lock().unwrap()
}

fn load_chats(store: &Store, filter: &str, chat_filter: i32) -> (Vec<UiChat>, i32) {
    let mut out = Vec::new();
    let mut total_unread = 0i32;
    let needle = filter.trim().to_lowercase();
    if let Ok(chats) = store.chats() {
        for (jid, name, last_ts, unread) in chats {
            if jid == "status@broadcast" {
                continue;
            }
            total_unread = total_unread.saturating_add(unread as i32);
            // contatos sincronizados do appstate sem nenhuma interação não
            // poluem a lista — aparecem ao buscar ou quando há mensagem
            if needle.is_empty() && last_ts == 0 {
                continue;
            }
            if chat_filter == 1 && unread == 0 {
                continue;
            }
            if chat_filter == 2 && !jid.ends_with("@g.us") {
                continue;
            }
            let display = name
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| chat_display_name(store, &jid));
            if !needle.is_empty() {
                let hay_name = display.to_lowercase();
                let hay_num = jid.split('@').next().unwrap_or(&jid).to_lowercase();
                let hay_phone = resolve_phone_display(store, &jid).to_lowercase();
                let hay_phone_digits: String =
                    hay_phone.chars().filter(|c| c.is_ascii_digit()).collect();
                if !hay_name.contains(&needle)
                    && !hay_num.contains(&needle)
                    && !hay_phone.contains(&needle)
                    && !hay_phone_digits.contains(&needle)
                {
                    continue;
                }
            }
            let last_msg = store
                .messages_for_chat(&jid, 1, None)
                .ok()
                .and_then(|m| m.into_iter().next());
            let (preview, last_from_me, last_status) = match last_msg {
                Some(m) => (
                    preview_text(&m.kind, m.body.as_deref()),
                    m.from_me,
                    m.status,
                ),
                None => (String::new(), false, String::new()),
            };
            out.push(UiChat {
                jid,
                name: display,
                preview: preview.chars().take(60).collect(),
                ts: last_ts,
                unread: unread as i32,
                last_from_me,
                last_status,
            });
        }
    }
    out.sort_by_key(|c| -c.ts);
    (out, total_unread)
}

fn qr_image(data: &str) -> Option<slint::Image> {
    let code = qrcode::QrCode::new(data).ok()?;
    let width = code.width();
    let data_vec = code.into_colors();
    let mut pixels = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(width as u32, width as u32);
    let buf = pixels.make_mut_bytes();
    for (i, c) in data_vec.iter().enumerate() {
        let v = if *c == qrcode::Color::Dark {
            0u8
        } else {
            255u8
        };
        buf[i * 4] = v;
        buf[i * 4 + 1] = v;
        buf[i * 4 + 2] = v;
        buf[i * 4 + 3] = 255;
    }
    Some(slint::Image::from_rgba8(pixels))
}

fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info,rz_client=info".into()),
        )
        .init();

    let path = std::env::args()
        .nth(1)
        .map(PathBuf::from)
        .unwrap_or_else(db_path);
    // o hub é o dono das contas: migra o banco legado in-place (sem copiar
    // `.db` separado do `-wal`) e instancia o backend com flock exclusivo.
    // Duas instâncias no mesmo banco corrompem o ratchet das sessões signal
    // — o flock sobrevive a kill -9 porque o kernel solta a trava na morte.
    let accounts_dir = path
        .parent()
        .map(|d| d.join("accounts"))
        .unwrap_or_else(|| PathBuf::from("accounts"));
    let hub = match rz_hub::AccountHub::open(&accounts_dir, Some(&path)) {
        Ok(h) => std::sync::Arc::new(h),
        Err(e) => return Err(anyhow::anyhow!("abrir registro de contas: {e}")),
    };
    let backend = match hub.backend(None) {
        Ok(b) => b,
        Err(rz_hub::HubError::Store(rz_store::StoreError::Locked(lock_path))) => {
            eprintln!(
                "Pulso já está rodando com este banco ({lock_path:?}).\n\
                 Feche a outra instância primeiro — duas instâncias corrompem a sessão."
            );
            std::process::exit(1);
        }
        Err(e) => return Err(anyhow::anyhow!("instanciar conta padrão: {e}")),
    };
    // a UI ainda é mono-conta nesta etapa: opera sobre o backend padrão,
    // que para instalações existentes é a conta migrada in-place
    let Some(client) = backend.as_whatsapp().cloned() else {
        return Err(anyhow::anyhow!(
            "conta padrão não é WhatsApp — a UI multi-conta chega na próxima etapa"
        ));
    };
    let store = std::sync::Arc::clone(client.store());
    let media_dir = client.media_dir().to_path_buf();
    let settings = Arc::new(std::sync::Mutex::new(AppSettings::load(&store)));
    client.set_auto_download_media(
        settings
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .auto_download_media,
    );

    // runtime tokio em thread separada — a thread principal é do Slint
    let client_clone = client.clone();
    let rt = tokio::runtime::Runtime::new()?;
    let rt_handle = rt.handle().clone();
    std::thread::spawn(move || {
        rt.block_on(async move {
            let c = client_clone.clone();
            tokio::spawn(async move {
                if let Err(e) = c.connect().await {
                    tracing::error!("falha ao conectar: {e}");
                }
            });
            // mantém o runtime vivo para sempre
            std::future::pending::<()>().await;
        });
    });

    // canal de eventos do cliente → UI
    let (ev_tx, ev_rx) = std_mpsc::channel::<Event>();
    let mut events = client.events();
    std::thread::spawn(move || {
        let rt2 = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("rt");
        rt2.block_on(async move {
            while let Ok(ev) = events.recv().await {
                if ev_tx.send(ev).is_err() {
                    break;
                }
            }
        });
    });

    ensure_desktop_integration();
    let _ = slint::set_xdg_app_id("pulso");
    let app = AppWindow::new()?;
    let weak = app.as_weak();

    // aplica configurações persistidas na UI
    {
        let cfg = settings.lock().unwrap();
        app.set_cfg_notifications_enabled(cfg.notifications_enabled);
        app.set_cfg_notifications_preview(cfg.notifications_preview);
        app.set_cfg_show_delivery_status(cfg.show_delivery_status);
        app.set_cfg_send_read_receipts(cfg.send_read_receipts);
        app.set_cfg_send_typing_indicator(cfg.send_typing_indicator);
        app.set_cfg_enter_to_send(cfg.enter_to_send);
        app.set_cfg_font_size_level(cfg.font_size_level);
        app.set_cfg_compact_chat_list(cfg.compact_chat_list);
        app.set_cfg_reopen_last_chat(cfg.reopen_last_chat);
        app.set_cfg_minimize_to_tray(cfg.minimize_to_tray);
        app.set_cfg_language(cfg.language);
        app.global::<I18n>().set_lang(cfg.language);
    }
    let (tray_tx, tray_rx) = std::sync::mpsc::channel::<tray::TrayCommand>();
    let tray_handle = tray::spawn(tray_tx, settings.lock().unwrap().language);
    app.set_app_version(SharedString::from(updater::CURRENT_VERSION));
    apply_quick_reactions(&app, &load_quick_reactions(&store));
    load_my_profile(&app, &client, &store);
    app.set_db_location(SharedString::from(path.to_string_lossy().as_ref()));
    app.set_has_camera(media_io::has_camera());

    // controles customizados da barra de título (substituem CSD do Wayland)
    // No Wayland, drag_window/drag_resize transferem o grab do ponteiro para o compositor,
    // então o Slint não recebe PointerReleased — sintetizamos o release para nunca travar cliques.
    let weak_drag = weak.clone();
    app.on_window_drag(move || {
        if let Some(app) = weak_drag.upgrade() {
            app.window().with_winit_window(|w| {
                let _ = w.drag_window();
            });
            app.window()
                .dispatch_event(slint::platform::WindowEvent::PointerReleased {
                    position: slint::LogicalPosition::new(0.0, 0.0),
                    button: slint::platform::PointerEventButton::Left,
                });
        }
    });
    let weak_min = weak.clone();
    app.on_window_minimize(move || {
        if let Some(app) = weak_min.upgrade() {
            app.window().with_winit_window(|w| {
                w.set_minimized(true);
            });
        }
    });
    let weak_max = weak.clone();
    app.on_window_maximize(move || {
        if let Some(app) = weak_max.upgrade() {
            let mut next = false;
            app.window().with_winit_window(|w| {
                next = !w.is_maximized();
                w.set_maximized(next);
            });
            app.set_window_maximized(next);
        }
    });
    let weak_close = weak.clone();
    let cfg_close = Arc::clone(&settings);
    let tray_close = tray_handle.clone();
    app.on_window_close(move || {
        let to_tray = cfg_close.lock().unwrap().minimize_to_tray && tray_close.is_active();
        if to_tray {
            if let Some(app) = weak_close.upgrade() {
                let _ = app.hide();
                return;
            }
        }
        let _ = slint::quit_event_loop();
    });
    let cfg_close_req = Arc::clone(&settings);
    let tray_close_req = tray_handle.clone();
    app.window().on_close_requested(move || {
        let to_tray = cfg_close_req.lock().unwrap().minimize_to_tray && tray_close_req.is_active();
        if to_tray {
            slint::CloseRequestResponse::HideWindow
        } else {
            let _ = slint::quit_event_loop();
            slint::CloseRequestResponse::HideWindow
        }
    });
    let weak_res = weak.clone();
    app.on_window_resize(move || {
        if let Some(app) = weak_res.upgrade() {
            app.window().with_winit_window(|w| {
                let _ = w.drag_resize_window(ResizeDirection::SouthEast);
            });
            app.window()
                .dispatch_event(slint::platform::WindowEvent::PointerReleased {
                    position: slint::LogicalPosition::new(0.0, 0.0),
                    button: slint::platform::PointerEventButton::Left,
                });
        }
    });

    // estado do chat corrente compartilhado com o worker
    let current_chat = Arc::new(std::sync::Mutex::new(String::new()));

    // avisos internos para a UI (falhas de envio etc.) — consumidos pelo timer
    let (notice_tx, notice_rx) = std::sync::mpsc::channel::<String>();

    // worker de envio dedicado: recebe (jid, texto, resposta-a?) e manda no runtime
    let (send_tx, mut send_rx) =
        tokio::sync::mpsc::channel::<(String, String, Option<(String, String)>)>(32);
    let client_send = client.clone();
    let notice_send = notice_tx.clone();
    rt_handle.spawn(async move {
        while let Some((jid, text, reply)) = send_rx.recv().await {
            if let Ok(jid) = jid.parse() {
                let fut = match &reply {
                    Some((qid, qsender)) => {
                        rz_client::send_text_reply(&client_send, &jid, &text, qid, qsender).await
                    }
                    None => send_text(&client_send, &jid, &text).await,
                };
                match fut {
                    Ok(id) => {
                        tracing::info!("enviada {id}");
                        let _ = notice_send.send("reload-chat".to_string());
                    }
                    Err(e) => {
                        tracing::warn!("falha ao enviar: {e}");
                        let _ = notice_send.send(format!("falha ao enviar: {e}"));
                    }
                }
            } else {
                let _ = notice_send.send(format!("destino inválido: {jid}"));
            }
        }
    });
    // socket de controle NDJSON (rz-control) usado pelo pulso-cli
    {
        let notice_tx2 = notice_tx.clone();
        let _guard = rt_handle.enter();
        let server = rz_control::ControlServer::new(rz_control::default_socket_path()).on_notice(
            Arc::new(move |what: &str| {
                let _ = notice_tx2.send(what.to_string());
            }),
        );
        match server.spawn(std::sync::Arc::clone(&hub)) {
            Ok(_) => tracing::info!("controle NDJSON ativo"),
            Err(e) => tracing::warn!("controle NDJSON indisponível: {e}"),
        }
    }

    // mensagem sendo respondida: (msg_id, sender) — setada pelo menu da bolha
    let reply_target = Arc::new(std::sync::Mutex::new(Option::<(String, String)>::None));
    // mensagem sendo editada: msg_id — o próximo envio vira send_edit
    let edit_target = Arc::new(std::sync::Mutex::new(Option::<String>::None));
    // mensagens selecionadas para encaminhar (msg_id)
    let forward_selected: Arc<std::sync::Mutex<Vec<String>>> =
        Arc::new(std::sync::Mutex::new(Vec::new()));
    // resultados da busca dentro da conversa atual: (lista de msg_id, índice atual)
    let in_chat_matches: Arc<std::sync::Mutex<(Vec<String>, usize)>> =
        Arc::new(std::sync::Mutex::new((Vec::new(), 0)));
    // cache de membros de grupos (chat_jid -> lista de nomes legíveis)
    let group_members_cache: Arc<std::sync::Mutex<std::collections::HashMap<String, Vec<String>>>> =
        Arc::new(std::sync::Mutex::new(std::collections::HashMap::new()));

    // callbacks da UI
    let store_cb = Arc::clone(&store);
    let rt_sel = Arc::clone(&reply_target);
    let et_sel = Arc::clone(&edit_target);
    let fs_sel = Arc::clone(&forward_selected);
    let cc = Arc::clone(&current_chat);
    let weak2 = weak.clone();
    let client_read = client.clone();
    let rt_read = rt_handle.clone();
    let cfg_sel = Arc::clone(&settings);
    let gm_sel = Arc::clone(&group_members_cache);
    let notice_sel = notice_tx.clone();
    let md_sel = media_dir.clone();
    app.on_chat_selected(move |jid| {
        *rt_sel.lock().unwrap() = None;
        *et_sel.lock().unwrap() = None;
        fs_sel.lock().unwrap().clear();
        if let Some(app) = weak2.upgrade() {
            app.set_reply_text(SharedString::from(""));
            app.set_is_editing(false);
            app.set_forward_select_mode(false);
            app.set_forward_selected_count(0);
            app.set_chat_search_open(false);
            app.set_chat_search_query(SharedString::from(""));
            app.set_chat_search_count(SharedString::from(""));
            app.set_highlighted_msg_id(SharedString::from(""));
            app.set_group_feedback(SharedString::from(""));
        }
        *cc.lock().unwrap() = jid.to_string();
        let _ = store_cb.kv_set("ui:last_chat", jid.as_bytes());
        let store = Arc::clone(&store_cb);
        let jid_string = jid.to_string();
        if let Some(app) = weak2.upgrade() {
            load_messages_into(&app, &store, &md_sel, &jid);
            set_current_chat_header(&app, &store, &jid);
            apply_group_members_to_ui(&app, &gm_sel, &jid_string);
        }
        // marca como lida: zera contador e avisa o remetente (se habilitado)
        let _ = store.chat_set_unread(&jid_string, 0);
        if let Some(app) = weak2.upgrade() {
            reload_chats(&app, &store, &ui_filter());
        }
        let send_receipts = cfg_sel.lock().unwrap().send_read_receipts;
        let client = client_read.clone();
        let store2 = Arc::clone(&store);
        let gm_bg = Arc::clone(&gm_sel);
        let notice_bg = notice_sel.clone();
        rt_read.spawn(async move {
            if send_receipts {
                let ids = store2
                    .unread_message_ids(&jid_string, 50)
                    .unwrap_or_default();
                if let (Ok(chat_jid), false) = (jid_string.parse(), ids.is_empty()) {
                    let _ = send_read_receipt(&client, &chat_jid, &ids, None).await;
                }
            }
            if let Ok(chat_jid) = jid_string.parse::<rz_client::Jid>() {
                if chat_jid.is_group() {
                    if let Ok(members) = rz_client::group_members(&client, &chat_jid).await {
                        let names = resolve_member_names(&client, &store2, &members);
                        gm_bg.lock().unwrap().insert(jid_string.clone(), names);
                        let _ = notice_bg.send("group-members".to_string());
                    }
                } else {
                    let _ = rz_client::subscribe_presence(&client, &chat_jid).await;
                }
            }
        });
    });

    let cc2 = Arc::clone(&current_chat);
    let send_tx2 = send_tx.clone();
    let rt_send = Arc::clone(&reply_target);
    let et_send = Arc::clone(&edit_target);
    let client_edit = client.clone();
    let rt_edit = rt_handle.clone();
    let notice_edit = notice_tx.clone();
    let weak_send = weak.clone();
    app.on_send_message(move |text| {
        let jid = cc2.lock().unwrap().clone();
        if jid.is_empty() {
            return;
        }
        // modo edição: o envio altera a mensagem original em vez de criar outra
        if let Some(mid) = et_send.lock().unwrap().take() {
            if let Some(app) = weak_send.upgrade() {
                app.set_reply_text(SharedString::from(""));
                app.set_is_editing(false);
            }
            let text = text.to_string();
            if text.trim().is_empty() {
                return;
            }
            let client = client_edit.clone();
            let notice = notice_edit.clone();
            rt_edit.spawn(async move {
                if let Ok(j) = jid.parse() {
                    match rz_client::send_edit(&client, &j, &mid, &text).await {
                        Ok(id) => {
                            tracing::info!("edição enviada {id}");
                            let _ = notice.send("reload-chat".to_string());
                            let _ = notice.send("toast:Mensagem editada".to_string());
                        }
                        Err(e) => {
                            tracing::warn!("falha edição: {e}");
                            let _ = notice.send(format!("falha edição: {e}"));
                        }
                    }
                }
            });
            return;
        }
        let reply = rt_send.lock().unwrap().take();
        let _ = send_tx2.try_send((jid, text.to_string(), reply));
    });

    // menu de ações da bolha: responder / encaminhar / fixar / reagir / copiar / editar / apagar
    let store_bc = Arc::clone(&store);
    let weak_bc = weak.clone();
    let rt_bc = Arc::clone(&reply_target);
    let et_bc = Arc::clone(&edit_target);
    let fs_bc = Arc::clone(&forward_selected);
    let cc_bc = Arc::clone(&current_chat);
    let client_act = client.clone();
    let rt_act = rt_handle.clone();
    let notice_act = notice_tx.clone();
    app.on_message_action(move |msg_id, action, arg| {
        let chat = cc_bc.lock().unwrap().clone();
        let Ok(Some(m)) = store_bc.message_by_id(msg_id.as_str()) else {
            return;
        };
        match action.as_str() {
            "reply" => {
                *et_bc.lock().unwrap() = None;
                *rt_bc.lock().unwrap() = Some((m.msg_id.clone(), m.sender.clone()));
                let preview: String = preview_text(&m.kind, m.body.as_deref())
                    .chars()
                    .take(60)
                    .collect();
                if let Some(app) = weak_bc.upgrade() {
                    app.set_is_editing(false);
                    app.set_reply_text(SharedString::from(format!("Responder: {preview}")));
                }
            }
            "forward" => {
                *rt_bc.lock().unwrap() = None;
                *et_bc.lock().unwrap() = None;
                let count = {
                    let mut sel = fs_bc.lock().unwrap();
                    if !sel.contains(&m.msg_id) {
                        sel.push(m.msg_id.clone());
                    }
                    sel.len()
                };
                if let Some(app) = weak_bc.upgrade() {
                    app.set_is_editing(false);
                    app.set_forward_select_mode(true);
                    app.set_forward_selected_count(count as i32);
                    app.set_reply_text(SharedString::from(forward_banner_text(count)));
                    sync_selected_flags(&app, &fs_bc.lock().unwrap());
                }
            }
            "pin" => {
                let preview: String = preview_text(&m.kind, m.body.as_deref())
                    .chars()
                    .take(100)
                    .collect();
                let payload = format!("{}\n{}", m.msg_id, preview);
                let _ = store_bc.kv_set(&format!("pin:{chat}"), payload.as_bytes());
                if let Some(app) = weak_bc.upgrade() {
                    app.set_pinned_msg_id(SharedString::from(m.msg_id.as_str()));
                    app.set_pinned_text(SharedString::from(preview));
                }
            }
            "unpin" => {
                let _ = store_bc.kv_delete(&format!("pin:{chat}"));
                if let Some(app) = weak_bc.upgrade() {
                    app.set_pinned_msg_id(SharedString::from(""));
                    app.set_pinned_text(SharedString::from(""));
                }
            }
            "react" => {
                let emoji = arg.to_string();
                let updated = promote_quick_reaction(&store_bc, &emoji);
                if let Some(app) = weak_bc.upgrade() {
                    apply_quick_reactions(&app, &updated);
                }
                let client = client_act.clone();
                let notice = notice_act.clone();
                let mid = m.msg_id.clone();
                // participant do alvo: remetente da original; mensagens
                // nossas em 1:1 não precisam de participant, mas o campo
                // é ignorado fora de grupo
                let sender = m.sender.parse().ok().or_else(|| chat.parse().ok());
                let from_me = m.from_me;
                rt_act.spawn(async move {
                    if let (Ok(chat_jid), Some(target)) = (chat.parse(), sender) {
                        match rz_client::send_reaction(
                            &client, &chat_jid, &mid, &target, &emoji, from_me,
                        )
                        .await
                        {
                            Ok(id) => {
                                tracing::info!("reação enviada {id}");
                                let _ = notice.send("reload-chat".to_string());
                            }
                            Err(e) => tracing::warn!("falha reação: {e}"),
                        }
                    }
                });
            }
            "copy" => {
                if let Some(body) = m.body.clone() {
                    copy_to_clipboard(&body);
                    let _ = notice_act.send("toast:Mensagem copiada".to_string());
                }
            }
            "edit" => {
                *rt_bc.lock().unwrap() = None;
                *et_bc.lock().unwrap() = Some(m.msg_id.clone());
                let body = m.body.clone().unwrap_or_default();
                let preview: String = body.chars().take(60).collect();
                if let Some(app) = weak_bc.upgrade() {
                    app.set_is_editing(true);
                    app.set_reply_text(SharedString::from(format!("Editando: {preview}")));
                    app.set_draft_text(SharedString::from(body));
                }
            }
            "delete_local" => {
                let _ = store_bc.message_delete_local(&m.msg_id);
                {
                    let mut sel = fs_bc.lock().unwrap();
                    sel.retain(|id| id != &m.msg_id);
                }
                if let Some(app) = weak_bc.upgrade() {
                    if app.get_pinned_msg_id().as_str() == m.msg_id {
                        let _ = store_bc.kv_delete(&format!("pin:{chat}"));
                        app.set_pinned_msg_id(SharedString::from(""));
                        app.set_pinned_text(SharedString::from(""));
                    }
                }
                let _ = notice_act.send("reload-chat".to_string());
                let _ = notice_act.send("toast:Mensagem apagada para você".to_string());
            }
            "revoke" => {
                let client = client_act.clone();
                let notice = notice_act.clone();
                let mid = m.msg_id.clone();
                rt_act.spawn(async move {
                    if let Ok(chat_jid) = chat.parse() {
                        match rz_client::send_revoke(&client, &chat_jid, &mid, true).await {
                            Ok(id) => {
                                tracing::info!("revogação enviada {id}");
                                let _ = notice.send("reload-chat".to_string());
                            }
                            Err(e) => tracing::warn!("falha revogação: {e}"),
                        }
                    }
                });
            }
            other => tracing::warn!("ação desconhecida: {other}"),
        }
    });

    // indicador de digitação — throttle de 4s, expira sozinho no receptor
    let cc_ty = Arc::clone(&current_chat);
    let client_ty = client.clone();
    let rt_ty = rt_handle.clone();
    let cfg_ty = Arc::clone(&settings);
    let last_typing = Arc::new(std::sync::Mutex::new(
        std::time::Instant::now() - std::time::Duration::from_secs(10),
    ));
    app.on_composing(move || {
        if !cfg_ty.lock().unwrap().send_typing_indicator {
            return;
        }
        let jid = cc_ty.lock().unwrap().clone();
        if jid.is_empty() {
            return;
        }
        {
            let mut last = last_typing.lock().unwrap();
            if last.elapsed().as_secs() < 4 {
                return;
            }
            *last = std::time::Instant::now();
        }
        let client = client_ty.clone();
        rt_ty.spawn(async move {
            if let Ok(jid) = jid.parse() {
                let _ = rz_client::send_typing(&client, &jid, true).await;
            }
        });
    });

    // ✕ do banner cancela resposta, edição ou seleção de encaminhamento
    let rt_clear = Arc::clone(&reply_target);
    let et_clear = Arc::clone(&edit_target);
    let fs_clear = Arc::clone(&forward_selected);
    let weak_clear = weak.clone();
    app.on_clear_reply(move || {
        *rt_clear.lock().unwrap() = None;
        let editing = et_clear.lock().unwrap().take().is_some();
        fs_clear.lock().unwrap().clear();
        if let Some(app) = weak_clear.upgrade() {
            app.set_reply_text(SharedString::from(""));
            app.set_is_editing(false);
            app.set_forward_select_mode(false);
            app.set_forward_selected_count(0);
            sync_selected_flags(&app, &[]);
            if editing {
                app.set_draft_text(SharedString::from(""));
            }
        }
    });

    // alternar seleção de uma mensagem no modo encaminhar
    let fs_tog = Arc::clone(&forward_selected);
    let weak_tog = weak.clone();
    app.on_toggle_forward_select(move |msg_id| {
        let id = msg_id.to_string();
        let (count, snapshot) = {
            let mut sel = fs_tog.lock().unwrap();
            if let Some(pos) = sel.iter().position(|x| x == &id) {
                sel.remove(pos);
            } else {
                sel.push(id);
            }
            (sel.len(), sel.clone())
        };
        if let Some(app) = weak_tog.upgrade() {
            app.set_forward_selected_count(count as i32);
            app.set_reply_text(SharedString::from(forward_banner_text(count)));
            sync_selected_flags(&app, &snapshot);
        }
    });

    // abrir modal "Encaminhar para..." a partir do botão de enviar
    let fs_open = Arc::clone(&forward_selected);
    let store_fwo = Arc::clone(&store);
    let weak_fwo = weak.clone();
    app.on_open_forward_modal(move || {
        let ids = fs_open.lock().unwrap().clone();
        if ids.is_empty() {
            return;
        }
        let preview = if ids.len() == 1 {
            store_fwo
                .message_by_id(&ids[0])
                .ok()
                .flatten()
                .map(|m| {
                    preview_text(&m.kind, m.body.as_deref())
                        .chars()
                        .take(80)
                        .collect::<String>()
                })
                .unwrap_or_else(|| "1 mensagem selecionada".into())
        } else {
            format!("{} mensagens selecionadas", ids.len())
        };
        if let Some(app) = weak_fwo.upgrade() {
            app.set_forward_preview(SharedString::from(preview));
            app.set_forward_status(SharedString::from(""));
            app.set_forward_modal_open(true);
        }
    });

    // ▶/⏹ reprodução controlada de áudio/vídeo inline
    let media_player = Arc::new(std::sync::Mutex::new(media_io::MediaPlayer::default()));
    let mp_play = Arc::clone(&media_player);
    let weak_play = weak.clone();
    app.on_play_media(move |msg_id, path| {
        let now_playing = mp_play
            .lock()
            .unwrap()
            .toggle(msg_id.as_str(), path.as_str());
        if let Some(app) = weak_play.upgrade() {
            app.set_playing_msg_id(SharedString::from(now_playing.as_str()));
            if now_playing.is_empty() {
                app.set_playing_progress(0.0);
                app.set_playing_time(SharedString::from(""));
            }
        }
    });

    // 📄 abrir documento (ou baixar sob demanda se ainda não estiver em disco)
    let rt_doc_open = rt_handle.clone();
    let client_doc_open = client.clone();
    let store_doc_open = Arc::clone(&store);
    let notice_doc_open = notice_tx.clone();
    let cc_doc_open = Arc::clone(&current_chat);
    let weak_doc_open = weak.clone();
    app.on_open_document(move |msg_id, path| {
        let path_str = path.to_string();
        if !path_str.is_empty() && std::path::Path::new(&path_str).exists() {
            let _ = std::process::Command::new("xdg-open")
                .arg("--")
                .arg(&path_str)
                .spawn();
            return;
        }
        let msg_id = msg_id.to_string();
        let client = client_doc_open.clone();
        let store = Arc::clone(&store_doc_open);
        let notice = notice_doc_open.clone();
        let cc = Arc::clone(&cc_doc_open);
        let weak = weak_doc_open.clone();
        let _ = notice.send("Baixando arquivo…".into());
        rt_doc_open.spawn(async move {
            match ensure_local_media(&client, &store, &msg_id, &path_str).await {
                Ok(local_path) => {
                    let _ = std::process::Command::new("xdg-open")
                        .arg("--")
                        .arg(&local_path)
                        .spawn();
                    let cur = cc.lock().unwrap_or_else(|e| e.into_inner()).clone();
                    let store_ui = Arc::clone(&store);
                    let md_ui = client.media_dir().to_path_buf();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(app) = weak.upgrade() {
                            if !cur.is_empty() {
                                load_messages_into(&app, &store_ui, &md_ui, &cur);
                            }
                        }
                    });
                }
                Err(e) => {
                    tracing::warn!("abrir documento {msg_id}: {e}");
                    let _ = notice.send(format!("Falha ao baixar arquivo: {e}"));
                }
            }
        });
    });

    // ⬇ salvar documento/mídia em disco via diálogo nativo
    let rt_doc_save = rt_handle.clone();
    let client_doc_save = client.clone();
    let store_doc_save = Arc::clone(&store);
    let notice_doc_save = notice_tx.clone();
    let cc_doc_save = Arc::clone(&current_chat);
    let weak_doc_save = weak.clone();
    app.on_save_document(move |msg_id, path, suggested_name| {
        let msg_id = msg_id.to_string();
        let path_str = path.to_string();
        let suggested = suggested_name.to_string();
        let client = client_doc_save.clone();
        let store = Arc::clone(&store_doc_save);
        let notice = notice_doc_save.clone();
        let cc = Arc::clone(&cc_doc_save);
        let weak = weak_doc_save.clone();
        rt_doc_save.spawn(async move {
            let need_download = path_str.is_empty() || !std::path::Path::new(&path_str).exists();
            if need_download {
                let _ = notice.send("Baixando arquivo…".into());
            }
            let local_path = match ensure_local_media(&client, &store, &msg_id, &path_str).await {
                Ok(p) => p,
                Err(e) => {
                    tracing::warn!("baixar documento {msg_id}: {e}");
                    let _ = notice.send(format!("Falha ao baixar arquivo: {e}"));
                    return;
                }
            };
            if need_download {
                let cur = cc.lock().unwrap_or_else(|e| e.into_inner()).clone();
                let store_ui = Arc::clone(&store);
                let weak_ui = weak.clone();
                let md_ui = client.media_dir().to_path_buf();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(app) = weak_ui.upgrade() {
                        if !cur.is_empty() {
                            load_messages_into(&app, &store_ui, &md_ui, &cur);
                        }
                    }
                });
            }
            let file_name = suggest_document_filename(&suggested, &local_path);
            let saved = tokio::task::spawn_blocking(move || {
                let Some(dest) = rfd::FileDialog::new()
                    .set_title("Salvar arquivo")
                    .set_file_name(&file_name)
                    .save_file()
                else {
                    return Ok(None);
                };
                std::fs::copy(&local_path, &dest)
                    .map(|_| Some(dest))
                    .map_err(|e| e.to_string())
            })
            .await;
            match saved {
                Ok(Ok(Some(dest))) => {
                    let fname = dest
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("arquivo");
                    let _ = notice.send(format!("Salvo: {fname}"));
                }
                Ok(Ok(None)) => {}
                Ok(Err(e)) => {
                    let _ = notice.send(format!("Erro ao salvar: {e}"));
                }
                Err(_) => {}
            }
        });
    });

    // gravação de mensagem de voz (PTT) pelo microfone
    let recorder: Arc<std::sync::Mutex<Option<media_io::AudioRecorder>>> =
        Arc::new(std::sync::Mutex::new(None));
    let rec_start = Arc::clone(&recorder);
    let weak_rec = weak.clone();
    let notice_rec = notice_tx.clone();
    let cc_rec = Arc::clone(&current_chat);
    let md_vs = media_dir.clone();
    app.on_voice_start(move || {
        if cc_rec.lock().unwrap().is_empty() {
            return;
        }
        let mut slot = rec_start.lock().unwrap();
        if slot.is_some() {
            return;
        }
        match media_io::AudioRecorder::start(&md_vs) {
            Ok(r) => {
                *slot = Some(r);
                if let Some(app) = weak_rec.upgrade() {
                    app.set_recording_audio(true);
                    app.set_recording_duration(SharedString::from("00:00"));
                }
            }
            Err(e) => {
                tracing::warn!("falha ao iniciar gravação: {e}");
                let _ = notice_rec.send(e);
            }
        }
    });

    let rec_cancel = Arc::clone(&recorder);
    let weak_rc = weak.clone();
    app.on_voice_cancel(move || {
        if let Some(r) = rec_cancel.lock().unwrap().take() {
            r.cancel();
        }
        if let Some(app) = weak_rc.upgrade() {
            app.set_recording_audio(false);
            app.set_recording_duration(SharedString::from("00:00"));
        }
    });

    let rec_send = Arc::clone(&recorder);
    let weak_rs = weak.clone();
    let cc_rs = Arc::clone(&current_chat);
    let client_rs = client.clone();
    let rt_rs = rt_handle.clone();
    let notice_rs = notice_tx.clone();
    app.on_voice_stop_send(move || {
        let Some(r) = rec_send.lock().unwrap().take() else {
            return;
        };
        if let Some(app) = weak_rs.upgrade() {
            app.set_recording_audio(false);
            app.set_recording_duration(SharedString::from("00:00"));
        }
        let jid = cc_rs.lock().unwrap().clone();
        if jid.is_empty() {
            r.cancel();
            return;
        }
        let client = client_rs.clone();
        let rt = rt_rs.clone();
        let notice = notice_rs.clone();
        std::thread::spawn(move || match r.stop() {
            Ok(path) => {
                let Ok(data) = std::fs::read(&path) else {
                    return;
                };
                rt.spawn(async move {
                    let Ok(jid) = jid.parse() else { return };
                    match rz_client::send_audio(
                        &client,
                        &jid,
                        &data,
                        "audio/ogg; codecs=opus",
                        true,
                    )
                    .await
                    {
                        Ok(id) => {
                            tracing::info!("mensagem de voz enviada {id}");
                            let local = path.to_string_lossy().into_owned();
                            let _ = client.store().message_set_media_path(&id, &local);
                            let _ = notice.send("reload-chat".to_string());
                        }
                        Err(e) => {
                            tracing::warn!("falha ao enviar voz: {e}");
                            let _ = notice.send(format!("falha ao enviar voz: {e}"));
                        }
                    }
                });
            }
            Err(e) => {
                let _ = notice.send(e);
            }
        });
    });

    // nova conversa por número
    let store_nc = Arc::clone(&store);
    let weak_nc = weak.clone();
    let cc_nc = Arc::clone(&current_chat);
    let md_nc = media_dir.clone();
    app.on_new_chat(move |input| {
        let digits: String = input.chars().filter(|c| c.is_ascii_digit()).collect();
        if digits.len() < 8 {
            return;
        }
        let jid = format!("{digits}@s.whatsapp.net");
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        let _ = store_nc.upsert_chat(&jid, None, now);
        *cc_nc.lock().unwrap() = jid.clone();
        if let Some(app) = weak_nc.upgrade() {
            reload_chats(&app, &store_nc, "");
            load_messages_into(&app, &store_nc, &md_nc, &jid);
            set_current_chat_header(&app, &store_nc, &jid);
        }
    });

    // busca global na sidebar: conversas + contatos do WhatsApp (nome/número) + mensagens
    let weak_s = weak.clone();
    let store_s = Arc::clone(&store);
    app.on_search_changed(move |text| {
        let q = text.to_string();
        *SEARCH_FILTER.lock().unwrap() = q.clone();
        if let Some(app) = weak_s.upgrade() {
            reload_chats(&app, &store_s, &q);
            update_global_search_results(&app, &store_s, &q);
        }
    });

    // abrir conversa a partir de contato encontrado na busca ou cartão de contato recebido
    let store_oc = Arc::clone(&store);
    let cc_oc = Arc::clone(&current_chat);
    let weak_oc = weak.clone();
    let md_oc = media_dir.clone();
    app.on_open_contact_chat(move |jid_or_phone, display_name| {
        let raw = jid_or_phone.trim();
        let jid = if raw.contains('@') {
            raw.to_string()
        } else {
            let digits: String = raw.chars().filter(|c| c.is_ascii_digit()).collect();
            if digits.len() < 6 {
                return;
            }
            format!("{digits}@s.whatsapp.net")
        };
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        let name_opt = (!display_name.trim().is_empty()).then(|| display_name.trim());
        let _ = store_oc.upsert_chat(&jid, name_opt, now);
        *cc_oc.lock().unwrap() = jid.clone();
        *SEARCH_FILTER.lock().unwrap() = String::new();
        if let Some(app) = weak_oc.upgrade() {
            app.set_active_tab(0);
            app.set_search_contacts(ModelRc::new(VecModel::from(Vec::<ContactItem>::new())));
            app.set_search_messages(ModelRc::new(VecModel::from(Vec::<SearchMsgItem>::new())));
            reload_chats(&app, &store_oc, "");
            load_messages_into(&app, &store_oc, &md_oc, &jid);
            set_current_chat_header(&app, &store_oc, &jid);
        }
    });

    // abrir conversa e destacar mensagem vinda da busca global
    let store_osm = Arc::clone(&store);
    let cc_osm = Arc::clone(&current_chat);
    let weak_osm = weak.clone();
    let md_osm = media_dir.clone();
    app.on_open_search_message(move |chat_jid, msg_id| {
        let jid = chat_jid.to_string();
        let mid = msg_id.to_string();
        *cc_osm.lock().unwrap() = jid.clone();
        if let Some(app) = weak_osm.upgrade() {
            app.set_active_tab(0);
            load_messages_into(&app, &store_osm, &md_osm, &jid);
            set_current_chat_header(&app, &store_osm, &jid);
            app.set_highlighted_msg_id(SharedString::from(mid.as_str()));
            sync_search_match_flags(&app, &[mid]);
        }
    });

    // busca dentro da conversa ativa
    let cc_cs = Arc::clone(&current_chat);
    let store_cs = Arc::clone(&store);
    let icm_cs = Arc::clone(&in_chat_matches);
    let weak_cs = weak.clone();
    app.on_chat_search_changed(move |query| {
        let q = query.trim().to_string();
        let jid = cc_cs.lock().unwrap().clone();
        if jid.is_empty() || q.is_empty() {
            *icm_cs.lock().unwrap() = (Vec::new(), 0);
            if let Some(app) = weak_cs.upgrade() {
                app.set_chat_search_count(SharedString::from(""));
                app.set_highlighted_msg_id(SharedString::from(""));
                sync_search_match_flags(&app, &[]);
            }
            return;
        }
        let ids: Vec<String> = store_cs
            .search_messages_in_chat(&jid, &q, 100)
            .unwrap_or_default()
            .into_iter()
            .map(|m| m.msg_id)
            .collect();
        let count = ids.len();
        let active_idx = count.saturating_sub(1);
        let active_id = ids.get(active_idx).cloned().unwrap_or_default();
        *icm_cs.lock().unwrap() = (ids.clone(), active_idx);
        if let Some(app) = weak_cs.upgrade() {
            let label = if count == 0 {
                "0".to_string()
            } else {
                format!("{} / {}", active_idx + 1, count)
            };
            app.set_chat_search_count(SharedString::from(label));
            app.set_highlighted_msg_id(SharedString::from(active_id));
            sync_search_match_flags(&app, &ids);
        }
    });

    let icm_step = Arc::clone(&in_chat_matches);
    let weak_step = weak.clone();
    app.on_chat_search_step(move |delta| {
        let (active_id, label) = {
            let mut guard = icm_step.lock().unwrap();
            let len = guard.0.len();
            if len == 0 {
                return;
            }
            let next = if delta < 0 {
                if guard.1 == 0 {
                    len - 1
                } else {
                    guard.1 - 1
                }
            } else {
                (guard.1 + 1) % len
            };
            guard.1 = next;
            (guard.0[next].clone(), format!("{} / {}", next + 1, len))
        };
        if let Some(app) = weak_step.upgrade() {
            app.set_chat_search_count(SharedString::from(label));
            app.set_highlighted_msg_id(SharedString::from(active_id));
        }
    });

    let icm_cls = Arc::clone(&in_chat_matches);
    let weak_cls = weak.clone();
    app.on_chat_search_close(move || {
        *icm_cls.lock().unwrap() = (Vec::new(), 0);
        if let Some(app) = weak_cls.upgrade() {
            app.set_chat_search_open(false);
            app.set_chat_search_query(SharedString::from(""));
            app.set_chat_search_count(SharedString::from(""));
            app.set_highlighted_msg_id(SharedString::from(""));
            sync_search_match_flags(&app, &[]);
        }
    });

    // compartilhamento de contatos: abrir modal, filtrar lista e enviar vCard
    let store_cso = Arc::clone(&store);
    let weak_cso = weak.clone();
    app.on_contact_share_open(move || {
        if let Some(app) = weak_cso.upgrade() {
            app.set_share_contact_filter(SharedString::from(""));
            app.set_share_manual_name(SharedString::from(""));
            app.set_share_manual_phone(SharedString::from(""));
            app.set_share_contacts(build_contact_items(&store_cso, "", 100));
            app.set_contact_share_modal_open(true);
        }
    });

    let store_css = Arc::clone(&store);
    let weak_css = weak.clone();
    app.on_contact_share_search(move |q| {
        if let Some(app) = weak_css.upgrade() {
            app.set_share_contacts(build_contact_items(&store_css, q.as_str(), 100));
        }
    });

    let cc_sc = Arc::clone(&current_chat);
    let client_sc = client.clone();
    let rt_sc = rt_handle.clone();
    let notice_sc = notice_tx.clone();
    app.on_send_contact(move |name, phone| {
        let jid_s = cc_sc.lock().unwrap().clone();
        if jid_s.is_empty() {
            return;
        }
        let name = name.trim().to_string();
        let phone = phone.trim().to_string();
        if name.is_empty() {
            return;
        }
        let client = client_sc.clone();
        let notice = notice_sc.clone();
        rt_sc.spawn(async move {
            if let Ok(jid) = jid_s.parse() {
                match rz_client::send_contact(&client, &jid, &name, &phone).await {
                    Ok(id) => {
                        tracing::info!("contato compartilhado {id}");
                        let _ = notice.send("reload-chat".to_string());
                        let _ = notice.send("toast:Contato compartilhado".to_string());
                    }
                    Err(e) => {
                        tracing::warn!("falha ao compartilhar contato: {e}");
                        let _ = notice.send(format!("falha contato: {e}"));
                    }
                }
            }
        });
    });

    // filtros rápidos da sidebar (Todas / Não lidas / Grupos)
    let weak_f = weak.clone();
    let store_f = Arc::clone(&store);
    app.on_filter_changed(move |filter| {
        *CHAT_FILTER.lock().unwrap() = filter;
        if let Some(app) = weak_f.upgrade() {
            reload_chats(&app, &store_f, &ui_filter());
        }
    });

    // configurações parametrizáveis
    let store_cfg = Arc::clone(&store);
    let cfg_bool = Arc::clone(&settings);
    app.on_setting_bool_changed(move |key, val| {
        cfg_bool
            .lock()
            .unwrap()
            .set_bool_key(&store_cfg, key.as_str(), val);
    });

    let store_font = Arc::clone(&store);
    let cfg_font = Arc::clone(&settings);
    app.on_setting_font_size_changed(move |level| {
        cfg_font
            .lock()
            .unwrap()
            .set_font_size_level(&store_font, level);
    });

    let store_lang = Arc::clone(&store);
    let cfg_lang = Arc::clone(&settings);
    let tray_lang = tray_handle.clone();
    app.on_setting_language_changed(move |lang| {
        cfg_lang.lock().unwrap().set_language(&store_lang, lang);
        tray_lang.set_language(lang);
    });

    // atualizador via GitHub Releases (sempre pede permissão antes de baixar/instalar)
    let pending_release: Arc<std::sync::Mutex<Option<updater::ReleaseInfo>>> =
        Arc::new(std::sync::Mutex::new(None));

    // checagem silenciosa em segundo plano ao iniciar (5s após abrir)
    {
        let pr_init = Arc::clone(&pending_release);
        let notice_init = notice_tx.clone();
        rt_handle.spawn(async move {
            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
            if let Ok(Some(rel)) = updater::check_latest_release().await {
                *pr_init.lock().unwrap() = Some(rel);
                let _ = notice_init.send("update-found".to_string());
            }
        });
    }

    let pr_chk = Arc::clone(&pending_release);
    let rt_upd = rt_handle.clone();
    let weak_upd = weak.clone();
    let notice_upd = notice_tx.clone();
    app.on_update_check(move || {
        if let Some(app) = weak_upd.upgrade() {
            app.set_update_busy(true);
            app.set_update_status(SharedString::from("Verificando GitHub Releases…"));
        }
        let pr = Arc::clone(&pr_chk);
        let notice = notice_upd.clone();
        rt_upd.spawn(async move {
            match updater::check_latest_release().await {
                Ok(Some(rel)) => {
                    *pr.lock().unwrap() = Some(rel);
                    let _ = notice.send("update-found".to_string());
                }
                Ok(None) => {
                    let _ = notice.send(format!(
                        "update-none:Você já está na versão mais recente (v{}).",
                        updater::CURRENT_VERSION
                    ));
                }
                Err(e) => {
                    let _ = notice.send(format!("update-err:{e}"));
                }
            }
        });
    });

    let pr_inst = Arc::clone(&pending_release);
    let rt_inst = rt_handle.clone();
    let weak_inst = weak.clone();
    let notice_inst = notice_tx.clone();
    app.on_update_install(move || {
        let Some(rel) = pr_inst.lock().unwrap().clone() else {
            return;
        };
        if let Some(app) = weak_inst.upgrade() {
            app.set_update_busy(true);
            app.set_update_status(SharedString::from(format!(
                "Baixando v{}…",
                rel.version
            )));
        }
        let notice = notice_inst.clone();
        rt_inst.spawn(async move {
            match updater::download_and_install(&rel).await {
                Ok(path) => {
                    let _ = notice.send(format!(
                        "update-installed:Atualização v{} instalada em {}. Reinicie o Pulso para usar a nova versão.",
                        rel.version,
                        path.display()
                    ));
                }
                Err(e) => {
                    let _ = notice.send(format!("update-err:{e}"));
                }
            }
        });
    });

    let pr_open = Arc::clone(&pending_release);
    app.on_update_open_release(move || {
        let url = pr_open
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|r| r.html_url.clone())
            .filter(|u| u.starts_with("https://"))
            .unwrap_or_else(|| {
                format!(
                    "https://github.com/{}/releases/latest",
                    updater::GITHUB_REPO
                )
            });
        let _ = std::process::Command::new("xdg-open")
            .arg("--")
            .arg(url)
            .spawn();
    });

    let weak_dis = weak.clone();
    app.on_update_dismiss(move || {
        if let Some(app) = weak_dis.upgrade() {
            app.set_update_modal_open(false);
        }
    });

    // perfil do contato: forçar atualização da foto
    let cc_av = Arc::clone(&current_chat);
    let client_av = client.clone();
    let rt_av = rt_handle.clone();
    app.on_refresh_contact_avatar(move || {
        let jid = cc_av.lock().unwrap().clone();
        if jid.is_empty() {
            return;
        }
        let client = client_av.clone();
        rt_av.spawn(async move {
            rz_client::avatar::refresh_profile_picture_bg(&client, &jid);
        });
    });

    // meu perfil: nome, recado e foto
    let client_mn = client.clone();
    let rt_mn = rt_handle.clone();
    let weak_mn = weak.clone();
    let notice_mn = notice_tx.clone();
    app.on_save_my_name(move |name| {
        let name = name.trim().to_string();
        if name.is_empty() {
            return;
        }
        if let Some(app) = weak_mn.upgrade() {
            app.set_my_initial(SharedString::from(initial_of(&name)));
            app.set_my_profile_feedback(SharedString::from("Salvando nome…"));
        }
        let client = client_mn.clone();
        let notice = notice_mn.clone();
        rt_mn.spawn(async move {
            match rz_client::avatar::update_pushname(&client, &name).await {
                Ok(()) => {
                    let _ = notice.send("profile-feedback:Nome atualizado!".to_string());
                }
                Err(e) => {
                    let _ = notice.send(format!("profile-feedback:Erro ao salvar nome: {e}"));
                }
            }
        });
    });

    let client_ma = client.clone();
    let rt_ma = rt_handle.clone();
    let weak_ma = weak.clone();
    let notice_ma = notice_tx.clone();
    app.on_save_my_about(move |about| {
        let about = about.trim().to_string();
        if let Some(app) = weak_ma.upgrade() {
            app.set_my_profile_feedback(SharedString::from("Salvando recado…"));
        }
        let client = client_ma.clone();
        let notice = notice_ma.clone();
        rt_ma.spawn(async move {
            match rz_client::avatar::set_profile_status(&client, &about).await {
                Ok(()) => {
                    let _ = notice.send("profile-feedback:Recado atualizado!".to_string());
                }
                Err(e) => {
                    let _ = notice.send(format!("profile-feedback:Erro ao salvar recado: {e}"));
                }
            }
        });
    });

    let client_mp = client.clone();
    let rt_mp = rt_handle.clone();
    let notice_mp = notice_tx.clone();
    let md_ma = media_dir.clone();
    app.on_change_my_avatar(move || {
        let client = client_mp.clone();
        let rt = rt_mp.clone();
        let notice = notice_mp.clone();
        let md_ma_inner = md_ma.clone();
        std::thread::spawn(move || {
            let Some(path) = rfd::FileDialog::new()
                .set_title("Escolher foto de perfil")
                .add_filter("Imagens", &["jpg", "jpeg", "png", "webp"])
                .pick_file()
            else {
                return;
            };
            match media_io::image_to_avatar_jpeg(&md_ma_inner, &path) {
                Ok(jpeg) => {
                    rt.spawn(async move {
                        match rz_client::avatar::set_profile_picture(&client, &jpeg).await {
                            Ok(_) => {
                                let _ = notice.send(
                                    "profile-feedback:Foto de perfil atualizada!".to_string(),
                                );
                            }
                            Err(e) => {
                                let _ = notice
                                    .send(format!("profile-feedback:Erro ao atualizar foto: {e}"));
                            }
                        }
                    });
                }
                Err(e) => {
                    let _ = notice.send(format!("profile-feedback:{e}"));
                }
            }
        });
    });

    // stories / status do whatsapp (status@broadcast)
    let store_st = Arc::clone(&store);
    let client_st_l = client.clone();
    let weak_stories = weak.clone();
    app.on_stories_load(move || {
        if let Some(app) = weak_stories.upgrade() {
            reload_stories(&app, &client_st_l, &store_st, None);
        }
    });

    let store_st2 = Arc::clone(&store);
    let client_st_l2 = client.clone();
    let weak_stories2 = weak.clone();
    app.on_story_select_author(move |author_jid| {
        if let Some(app) = weak_stories2.upgrade() {
            reload_stories(&app, &client_st_l2, &store_st2, Some(author_jid.as_str()));
        }
    });

    let client_pts = client.clone();
    let rt_pts = rt_handle.clone();
    let notice_pts = notice_tx.clone();
    app.on_post_text_status(move |text| {
        let text = text.to_string();
        let client = client_pts.clone();
        let notice = notice_pts.clone();
        rt_pts.spawn(async move {
            match rz_client::post_text_status(&client, &text).await {
                Ok(_) => {
                    let _ = notice.send("reload-stories".to_string());
                }
                Err(e) => {
                    let _ = notice.send(format!("erro status: {e}"));
                }
            }
        });
    });

    let client_pis = client.clone();
    let rt_pis = rt_handle.clone();
    let notice_pis = notice_tx.clone();
    app.on_post_image_status(move || {
        let client = client_pis.clone();
        let rt = rt_pis.clone();
        let notice = notice_pis.clone();
        std::thread::spawn(move || {
            let Some(path) = rfd::FileDialog::new()
                .set_title("Escolher imagem para Status")
                .add_filter("Imagens", &["jpg", "jpeg", "png", "webp"])
                .pick_file()
            else {
                return;
            };
            let Ok(data) = std::fs::read(&path) else {
                return;
            };
            let ext = path
                .extension()
                .map(|e| e.to_string_lossy().to_lowercase())
                .unwrap_or_default();
            let mime = if ext == "png" {
                "image/png"
            } else if ext == "webp" {
                "image/webp"
            } else {
                "image/jpeg"
            };
            let local = path.to_string_lossy().into_owned();
            rt.spawn(async move {
                match rz_client::post_image_status(&client, &data, mime, None, &local).await {
                    Ok(_) => {
                        let _ = notice.send("reload-stories".to_string());
                    }
                    Err(e) => {
                        let _ = notice.send(format!("erro imagem status: {e}"));
                    }
                }
            });
        });
    });

    // desafixar mensagem pelo X da faixa no topo
    let cc_unp = Arc::clone(&current_chat);
    let store_unp = Arc::clone(&store);
    let weak_unp = weak.clone();
    app.on_unpin_message(move || {
        let chat = cc_unp.lock().unwrap().clone();
        if !chat.is_empty() {
            let _ = store_unp.kv_delete(&format!("pin:{chat}"));
        }
        if let Some(app) = weak_unp.upgrade() {
            app.set_pinned_msg_id(SharedString::from(""));
            app.set_pinned_text(SharedString::from(""));
        }
    });

    // encaminhar mensagens selecionadas para 1 ou mais conversas
    let fs_send = Arc::clone(&forward_selected);
    let client_fw = client.clone();
    let store_fw = Arc::clone(&store);
    let rt_fw = rt_handle.clone();
    let weak_fw = weak.clone();
    let notice_fw = notice_tx.clone();
    app.on_forward_to_chat(move |target_jid| {
        let ids = fs_send.lock().unwrap().clone();
        if ids.is_empty() {
            return;
        }
        let mut msgs: Vec<rz_store::StoredMessage> = ids
            .iter()
            .filter_map(|id| store_fw.message_by_id(id).ok().flatten())
            .collect();
        if msgs.is_empty() {
            return;
        }
        msgs.sort_by_key(|m| m.ts);
        let target_str = target_jid.to_string();
        let target_name = chat_display_name(&store_fw, &target_str);
        if let Some(app) = weak_fw.upgrade() {
            app.set_forward_status(SharedString::from(format!(
                "Encaminhando {} para {target_name}…",
                if msgs.len() == 1 {
                    "1 mensagem".to_string()
                } else {
                    format!("{} mensagens", msgs.len())
                }
            )));
        }
        let client = client_fw.clone();
        let notice = notice_fw.clone();
        rt_fw.spawn(async move {
            let Ok(jid) = target_str.parse::<rz_client::Jid>() else {
                return;
            };
            let total = msgs.len();
            let mut sent = 0usize;
            let mut last_err = None;
            for m in msgs {
                let res = if let Some(path) = m.media_path.as_deref() {
                    if let Ok(data) = std::fs::read(path) {
                        match m.kind.as_str() {
                            "image" => {
                                let mime = if path.ends_with(".png") {
                                    "image/png"
                                } else {
                                    "image/jpeg"
                                };
                                rz_client::send_image(&client, &jid, &data, mime, m.body.as_deref())
                                    .await
                            }
                            "audio" | "ptt" => {
                                rz_client::send_audio(
                                    &client,
                                    &jid,
                                    &data,
                                    "audio/ogg; codecs=opus",
                                    m.kind == "ptt",
                                )
                                .await
                            }
                            "video" => {
                                rz_client::send_video(
                                    &client,
                                    &jid,
                                    &data,
                                    "video/mp4",
                                    m.body.as_deref(),
                                )
                                .await
                            }
                            "gif" => {
                                rz_client::send_gif(&client, &jid, &data, m.body.as_deref()).await
                            }
                            "sticker" => rz_client::send_sticker(&client, &jid, &data).await,
                            _ => {
                                let fname = std::path::Path::new(path)
                                    .file_name()
                                    .map(|f| f.to_string_lossy().into_owned())
                                    .unwrap_or_else(|| "arquivo".into());
                                rz_client::send_document(
                                    &client,
                                    &jid,
                                    &data,
                                    "application/octet-stream",
                                    &fname,
                                    None,
                                )
                                .await
                            }
                        }
                    } else {
                        send_text(&client, &jid, m.body.as_deref().unwrap_or("")).await
                    }
                } else {
                    send_text(&client, &jid, m.body.as_deref().unwrap_or("")).await
                };
                match res {
                    Ok(id) => {
                        if let Some(p) = m.media_path.as_deref() {
                            let _ = client.store().message_set_media_path(&id, p);
                        }
                        sent += 1;
                    }
                    Err(e) => {
                        last_err = Some(e.to_string());
                    }
                }
            }
            if sent == total {
                let msg = if total == 1 {
                    format!("forward-ok:Encaminhada para {target_name}!")
                } else {
                    format!("forward-ok:{total} mensagens encaminhadas para {target_name}!")
                };
                let _ = notice.send(msg);
                let _ = notice.send("reload-chat".to_string());
            } else if sent > 0 {
                let _ = notice.send(format!(
                    "forward-ok:{sent}/{total} encaminhadas para {target_name} (erro: {})",
                    last_err.unwrap_or_default()
                ));
                let _ = notice.send("reload-chat".to_string());
            } else {
                let _ = notice.send(format!(
                    "forward-ok:Erro ao encaminhar: {}",
                    last_err.unwrap_or_else(|| "falha desconhecida".into())
                ));
            }
        });
    });

    let fs_close = Arc::clone(&forward_selected);
    let weak_fwc = weak.clone();
    app.on_forward_close(move || {
        fs_close.lock().unwrap().clear();
        if let Some(app) = weak_fwc.upgrade() {
            app.set_forward_modal_open(false);
            app.set_forward_status(SharedString::from(""));
            app.set_forward_select_mode(false);
            app.set_forward_selected_count(0);
            app.set_reply_text(SharedString::from(""));
            sync_selected_flags(&app, &[]);
        }
    });

    // editar nome do grupo
    let cc_rg = Arc::clone(&current_chat);
    let client_rg = client.clone();
    let rt_rg = rt_handle.clone();
    let weak_rg = weak.clone();
    let notice_rg = notice_tx.clone();
    app.on_rename_group(move |new_name| {
        let jid_s = cc_rg.lock().unwrap().clone();
        let trimmed = new_name.trim().to_string();
        if jid_s.is_empty() || trimmed.is_empty() {
            return;
        }
        if let Some(app) = weak_rg.upgrade() {
            app.set_group_feedback(SharedString::from("Atualizando nome do grupo…"));
        }
        let client = client_rg.clone();
        let notice = notice_rg.clone();
        rt_rg.spawn(async move {
            if let Ok(jid) = jid_s.parse::<rz_client::Jid>() {
                match rz_client::set_group_subject(&client, &jid, &trimmed).await {
                    Ok(()) => {
                        let _ = notice.send("group-renamed".to_string());
                    }
                    Err(e) => {
                        let _ = notice.send(format!("group-feedback:Erro ao renomear: {e}"));
                    }
                }
            }
        });
    });

    // anexo tipado: imagem / áudio / vídeo / documento
    let cc3 = Arc::clone(&current_chat);
    let client_attach = client.clone();
    let rt_attach = rt_handle.clone();
    let notice_attach = notice_tx.clone();
    app.on_attach_typed(move |kind| {
        let jid = cc3.lock().unwrap().clone();
        if jid.is_empty() {
            return;
        }
        let kind = kind.to_string();
        let client = client_attach.clone();
        let rt = rt_attach.clone();
        let notice = notice_attach.clone();
        std::thread::spawn(move || {
            let dialog = match kind.as_str() {
                "image" => rfd::FileDialog::new()
                    .set_title("Enviar imagem")
                    .add_filter("Imagens", &["jpg", "jpeg", "png", "webp", "gif"]),
                "audio" => rfd::FileDialog::new()
                    .set_title("Enviar áudio")
                    .add_filter("Áudio", &["ogg", "opus", "mp3", "m4a", "wav", "aac"]),
                "video" => rfd::FileDialog::new()
                    .set_title("Enviar vídeo")
                    .add_filter("Vídeo", &["mp4", "mov", "mkv", "webm"]),
                _ => rfd::FileDialog::new().set_title("Enviar documento"),
            };
            let Some(path) = dialog.pick_file() else {
                return;
            };
            let Ok(data) = std::fs::read(&path) else {
                return;
            };
            let filename = path
                .file_name()
                .map(|f| f.to_string_lossy().into_owned())
                .unwrap_or_else(|| "arquivo".into());
            let ext = path
                .extension()
                .map(|e| e.to_string_lossy().to_lowercase())
                .unwrap_or_default();
            rt.spawn(async move {
                let Ok(jid) = jid.parse() else { return };
                let result = match kind.as_str() {
                    "image" => {
                        let mime = if ext == "png" {
                            "image/png"
                        } else if ext == "webp" {
                            "image/webp"
                        } else {
                            "image/jpeg"
                        };
                        rz_client::send_image(&client, &jid, &data, mime, None).await
                    }
                    "audio" => {
                        let mime = match ext.as_str() {
                            "mp3" => "audio/mpeg",
                            "m4a" | "aac" => "audio/mp4",
                            "wav" => "audio/wav",
                            _ => "audio/ogg; codecs=opus",
                        };
                        rz_client::send_audio(&client, &jid, &data, mime, false).await
                    }
                    "video" => rz_client::send_video(&client, &jid, &data, "video/mp4", None).await,
                    _ => {
                        let mime = mime_guess::from_path(&path)
                            .first_raw()
                            .unwrap_or("application/octet-stream")
                            .to_string();
                        rz_client::send_document(&client, &jid, &data, &mime, &filename, None).await
                    }
                };
                match result {
                    Ok(id) => {
                        tracing::info!("mídia enviada {id}");
                        let local = path.to_string_lossy().into_owned();
                        let _ = client.store().message_set_media_path(&id, &local);
                        let _ = notice.send("reload-chat".to_string());
                    }
                    Err(e) => {
                        tracing::warn!("falha ao enviar mídia: {e}");
                        let _ = notice.send(format!("falha ao enviar mídia: {e}"));
                    }
                }
            });
        });
    });

    // câmera ao vivo (viewfinder) + captura interativa
    let camera_stream: Arc<std::sync::Mutex<Option<media_io::CameraStream>>> =
        Arc::new(std::sync::Mutex::new(None));
    let pending_photo: Arc<std::sync::Mutex<Option<PathBuf>>> =
        Arc::new(std::sync::Mutex::new(None));

    let cam_open = Arc::clone(&camera_stream);
    let weak_co = weak.clone();
    let notice_co = notice_tx.clone();
    let md_co2 = media_dir.clone();
    app.on_camera_open(move || {
        if let Some(app) = weak_co.upgrade() {
            app.set_camera_preview_open(true);
            app.set_camera_captured(false);
            app.set_camera_has_frame(false);
        }
        let cam = Arc::clone(&cam_open);
        let notice = notice_co.clone();
        let md_co_inner = md_co2.clone();
        std::thread::spawn(move || {
            if let Some(old) = cam.lock().unwrap().take() {
                old.stop();
            }
            match media_io::CameraStream::start(&md_co_inner) {
                Ok(stream) => {
                    *cam.lock().unwrap() = Some(stream);
                }
                Err(e) => {
                    tracing::warn!("falha ao abrir câmera: {e}");
                    let _ = notice.send(format!("câmera: {e}"));
                    let _ = notice.send("camera-close".to_string());
                }
            }
        });
    });

    let cam_snap = Arc::clone(&camera_stream);
    let pp_snap = Arc::clone(&pending_photo);
    let weak_snap = weak.clone();
    let notice_snap = notice_tx.clone();
    app.on_camera_snap(move || {
        let taken = cam_snap.lock().unwrap().take();
        let Some(stream) = taken else {
            return;
        };
        let res = stream.snapshot_to_jpeg();
        stream.stop();
        match res {
            Ok(path) => {
                if let Some(old) = pp_snap.lock().unwrap().replace(path.clone()) {
                    let _ = std::fs::remove_file(old);
                }
                if let Some(app) = weak_snap.upgrade() {
                    if let Ok(img) = slint::Image::load_from_path(&path) {
                        app.set_camera_preview_image(img);
                        app.set_camera_has_frame(true);
                    }
                    app.set_camera_captured(true);
                }
            }
            Err(e) => {
                tracing::warn!("falha ao capturar frame: {e}");
                let _ = notice_snap.send(format!("câmera: {e}"));
            }
        }
    });

    let cam_retake = Arc::clone(&camera_stream);
    let pp_retake = Arc::clone(&pending_photo);
    let weak_rt = weak.clone();
    let notice_rt = notice_tx.clone();
    let md_rt2 = media_dir.clone();
    app.on_camera_retake(move || {
        if let Some(old) = pp_retake.lock().unwrap().take() {
            let _ = std::fs::remove_file(old);
        }
        if let Some(app) = weak_rt.upgrade() {
            app.set_camera_captured(false);
            app.set_camera_has_frame(false);
        }
        let cam = Arc::clone(&cam_retake);
        let notice = notice_rt.clone();
        let md_rt_inner = md_rt2.clone();
        std::thread::spawn(move || {
            if let Some(old) = cam.lock().unwrap().take() {
                old.stop();
            }
            match media_io::CameraStream::start(&md_rt_inner) {
                Ok(stream) => {
                    *cam.lock().unwrap() = Some(stream);
                }
                Err(e) => {
                    let _ = notice.send(format!("câmera: {e}"));
                    let _ = notice.send("camera-close".to_string());
                }
            }
        });
    });

    let cam_cancel = Arc::clone(&camera_stream);
    let pp_cancel = Arc::clone(&pending_photo);
    let weak_cc = weak.clone();
    app.on_camera_cancel(move || {
        if let Some(stream) = cam_cancel.lock().unwrap().take() {
            std::thread::spawn(move || stream.stop());
        }
        if let Some(p) = pp_cancel.lock().unwrap().take() {
            let _ = std::fs::remove_file(p);
        }
        if let Some(app) = weak_cc.upgrade() {
            app.set_camera_preview_open(false);
            app.set_camera_captured(false);
            app.set_camera_has_frame(false);
        }
    });

    let cam_send = Arc::clone(&camera_stream);
    let pp_send = Arc::clone(&pending_photo);
    let weak_cs = weak.clone();
    let cc_cam = Arc::clone(&current_chat);
    let client_cam = client.clone();
    let rt_cam = rt_handle.clone();
    let notice_cam = notice_tx.clone();
    app.on_camera_send(move || {
        if let Some(stream) = cam_send.lock().unwrap().take() {
            std::thread::spawn(move || stream.stop());
        }
        let Some(path) = pp_send.lock().unwrap().take() else {
            return;
        };
        if let Some(app) = weak_cs.upgrade() {
            app.set_camera_preview_open(false);
            app.set_camera_captured(false);
            app.set_camera_has_frame(false);
        }
        let jid = cc_cam.lock().unwrap().clone();
        if jid.is_empty() {
            let _ = std::fs::remove_file(path);
            return;
        }
        let client = client_cam.clone();
        let notice = notice_cam.clone();
        rt_cam.spawn(async move {
            let Ok(data) = std::fs::read(&path) else {
                return;
            };
            let Ok(jid) = jid.parse() else { return };
            match rz_client::send_image(&client, &jid, &data, "image/jpeg", None).await {
                Ok(id) => {
                    tracing::info!("foto da câmera enviada {id}");
                    let local = path.to_string_lossy().into_owned();
                    let _ = client.store().message_set_media_path(&id, &local);
                    let _ = notice.send("reload-chat".to_string());
                }
                Err(e) => {
                    tracing::warn!("falha ao enviar foto: {e}");
                    let _ = notice.send(format!("falha ao enviar foto: {e}"));
                }
            }
        });
    });

    // colar imagem da área de transferência (Ctrl+V) com prévia e legenda opcional
    let pending_paste: Arc<std::sync::Mutex<Option<media_io::PastedImage>>> =
        Arc::new(std::sync::Mutex::new(None));
    let paste_gen: Arc<std::sync::atomic::AtomicU64> =
        Arc::new(std::sync::atomic::AtomicU64::new(0));

    let cc_paste = Arc::clone(&current_chat);
    let pp_open = Arc::clone(&pending_paste);
    let pg_open = Arc::clone(&paste_gen);
    let weak_paste = weak.clone();
    let notice_paste = notice_tx.clone();
    let md_pc = media_dir.clone();
    app.on_paste_clipboard_image(move || {
        let jid = cc_paste.lock().map(|g| g.clone()).unwrap_or_default();
        if jid.is_empty() {
            return false;
        }
        let Some(source) = media_io::detect_clipboard_image_source() else {
            return false;
        };
        let gen = pg_open.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
        if let Ok(mut guard) = pp_open.lock() {
            if let Some(old) = guard.take() {
                let _ = std::fs::remove_file(old.path);
            }
        }
        if let Some(app) = weak_paste.upgrade() {
            app.set_paste_caption(SharedString::new());
            app.set_paste_has_image(false);
            app.set_paste_preview_loading(true);
            app.set_paste_preview_open(true);
            app.set_focus_paste_caption_seq(app.get_focus_paste_caption_seq() + 1);
        }
        let pp = Arc::clone(&pp_open);
        let pg = Arc::clone(&pg_open);
        let weak_ui = weak_paste.clone();
        let notice = notice_paste.clone();
        let md_pc_inner = md_pc.clone();
        std::thread::spawn(move || {
            let res = media_io::read_clipboard_image(&md_pc_inner, source);
            if pg.load(std::sync::atomic::Ordering::SeqCst) != gen {
                if let Ok(pasted) = res {
                    let _ = std::fs::remove_file(pasted.path);
                }
                return;
            }
            match res {
                Ok(pasted) => {
                    let path_for_ui = pasted.path.clone();
                    if let Ok(mut guard) = pp.lock() {
                        if let Some(old) = guard.replace(pasted) {
                            let _ = std::fs::remove_file(old.path);
                        }
                    }
                    let _ = slint::invoke_from_event_loop(move || {
                        if pg.load(std::sync::atomic::Ordering::SeqCst) != gen {
                            return;
                        }
                        if let Some(app) = weak_ui.upgrade() {
                            app.set_paste_preview_loading(false);
                            match slint::Image::load_from_path(&path_for_ui) {
                                Ok(img) => {
                                    app.set_paste_preview_image(img);
                                    app.set_paste_has_image(true);
                                    app.set_focus_paste_caption_seq(
                                        app.get_focus_paste_caption_seq() + 1,
                                    );
                                }
                                Err(e) => {
                                    tracing::warn!(
                                        "falha ao carregar prévia da imagem colada: {e}"
                                    );
                                    app.set_paste_preview_open(false);
                                    let _ =
                                        notice.send(format!("erro ao abrir imagem colada: {e}"));
                                }
                            }
                        }
                    });
                }
                Err(e) => {
                    tracing::warn!("falha ao colar imagem: {e}");
                    let err_msg = format!("colar imagem: {e}");
                    let _ = slint::invoke_from_event_loop(move || {
                        if pg.load(std::sync::atomic::Ordering::SeqCst) != gen {
                            return;
                        }
                        if let Some(app) = weak_ui.upgrade() {
                            app.set_paste_preview_loading(false);
                            app.set_paste_preview_open(false);
                            app.set_focus_composer_seq(app.get_focus_composer_seq() + 1);
                        }
                        let _ = notice.send(err_msg);
                    });
                }
            }
        });
        true
    });

    let pp_cancel = Arc::clone(&pending_paste);
    let pg_cancel = Arc::clone(&paste_gen);
    let weak_pc = weak.clone();
    app.on_paste_image_cancel(move || {
        pg_cancel.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if let Ok(mut guard) = pp_cancel.lock() {
            if let Some(old) = guard.take() {
                let _ = std::fs::remove_file(old.path);
            }
        }
        if let Some(app) = weak_pc.upgrade() {
            app.set_paste_preview_open(false);
            app.set_paste_preview_loading(false);
            app.set_paste_has_image(false);
            app.set_paste_caption(SharedString::new());
            app.set_focus_composer_seq(app.get_focus_composer_seq() + 1);
        }
    });

    let pp_send = Arc::clone(&pending_paste);
    let pg_send = Arc::clone(&paste_gen);
    let weak_ps = weak.clone();
    let cc_ps = Arc::clone(&current_chat);
    let client_ps = client.clone();
    let rt_ps = rt_handle.clone();
    let notice_ps = notice_tx.clone();
    app.on_paste_image_send(move |caption| {
        pg_send.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let pasted = pp_send.lock().ok().and_then(|mut g| g.take());
        if let Some(app) = weak_ps.upgrade() {
            app.set_paste_preview_open(false);
            app.set_paste_preview_loading(false);
            app.set_paste_has_image(false);
            app.set_paste_caption(SharedString::new());
            app.set_focus_composer_seq(app.get_focus_composer_seq() + 1);
        }
        let Some(pasted) = pasted else {
            return;
        };
        let jid = cc_ps.lock().map(|g| g.clone()).unwrap_or_default();
        if jid.is_empty() {
            let _ = std::fs::remove_file(pasted.path);
            return;
        }
        let caption_trimmed = caption.trim().to_string();
        let caption_opt = if caption_trimmed.is_empty() {
            None
        } else {
            Some(caption_trimmed)
        };
        let client = client_ps.clone();
        let notice = notice_ps.clone();
        rt_ps.spawn(async move {
            let Ok(data) = std::fs::read(&pasted.path) else {
                let _ = notice.send("falha ao ler imagem colada".to_string());
                return;
            };
            let Ok(jid) = jid.parse() else { return };
            match rz_client::send_image(&client, &jid, &data, &pasted.mime, caption_opt.as_deref())
                .await
            {
                Ok(id) => {
                    tracing::info!("imagem colada enviada {id}");
                    let local = pasted.path.to_string_lossy().into_owned();
                    let _ = client.store().message_set_media_path(&id, &local);
                    let _ = notice.send("reload-chat".to_string());
                }
                Err(e) => {
                    tracing::warn!("falha ao enviar imagem colada: {e}");
                    let _ = notice.send(format!("falha ao enviar imagem: {e}"));
                }
            }
        });
    });

    // busca e envio de GIFs (provider aberto Tenor)
    let pending_gifs: Arc<std::sync::Mutex<Option<Result<Vec<media_io::GifResult>, String>>>> =
        Arc::new(std::sync::Mutex::new(None));
    let pg_search = Arc::clone(&pending_gifs);
    let weak_gs = weak.clone();
    let rt_gs = rt_handle.clone();
    let notice_gs = notice_tx.clone();
    app.on_gif_search(move |query| {
        if let Some(app) = weak_gs.upgrade() {
            app.set_gif_loading(true);
            app.set_gif_status(SharedString::from(""));
        }
        let q = query.to_string();
        let pg = Arc::clone(&pg_search);
        let notice = notice_gs.clone();
        rt_gs.spawn(async move {
            let res = media_io::search_gifs(&q).await;
            *pg.lock().unwrap() = Some(res);
            let _ = notice.send("gif-results".to_string());
        });
    });

    let cc_gif = Arc::clone(&current_chat);
    let client_gif = client.clone();
    let rt_gif = rt_handle.clone();
    let notice_gif = notice_tx.clone();
    app.on_gif_send(move |mp4_url| {
        let jid = cc_gif.lock().unwrap().clone();
        if jid.is_empty() {
            return;
        }
        let url = mp4_url.to_string();
        let client = client_gif.clone();
        let notice = notice_gif.clone();
        rt_gif.spawn(async move {
            let Ok(jid) = jid.parse() else { return };
            match media_io::download_gif_mp4(&url).await {
                Ok(bytes) => match rz_client::send_gif(&client, &jid, &bytes, None).await {
                    Ok(id) => {
                        tracing::info!("GIF enviado {id}");
                        let local = client.media_dir().join(format!("{id}.mp4"));
                        let _ = std::fs::create_dir_all(client.media_dir());
                        let _ = std::fs::write(&local, &bytes);
                        let _ = client
                            .store()
                            .message_set_media_path(&id, &local.to_string_lossy());
                        let _ = notice.send("reload-chat".to_string());
                    }
                    Err(e) => {
                        tracing::warn!("falha ao enviar GIF: {e}");
                        let _ = notice.send(format!("falha ao enviar GIF: {e}"));
                    }
                },
                Err(e) => {
                    tracing::warn!("falha ao baixar GIF: {e}");
                    let _ = notice.send(format!("falha ao baixar GIF: {e}"));
                }
            }
        });
    });

    // figurinhas (stickers) locais + envio de nova imagem como figurinha
    let weak_sl = weak.clone();
    let md_sl = media_dir.clone();
    app.on_sticker_load(move || {
        let paths = media_io::list_local_stickers(&md_sl);
        let items: Vec<StickerItem> = paths
            .into_iter()
            .filter_map(|p| {
                let img = slint::Image::load_from_path(&p).ok()?;
                Some(StickerItem {
                    path: SharedString::from(p.to_string_lossy().as_ref()),
                    img,
                })
            })
            .collect();
        if let Some(app) = weak_sl.upgrade() {
            app.set_local_stickers(ModelRc::new(VecModel::from(items)));
        }
    });

    let cc_st = Arc::clone(&current_chat);
    let client_st = client.clone();
    let rt_st = rt_handle.clone();
    let notice_st = notice_tx.clone();
    let md_ss = media_dir.clone();
    app.on_sticker_send(move |path| {
        let jid = cc_st.lock().unwrap().clone();
        if jid.is_empty() {
            return;
        }
        let path = PathBuf::from(path.as_str());
        let client = client_st.clone();
        let rt = rt_st.clone();
        let notice = notice_st.clone();
        let md_ss_inner = md_ss.clone();
        std::thread::spawn(
            move || match media_io::image_to_webp_sticker(&md_ss_inner, &path) {
                Ok(webp) => {
                    rt.spawn(async move {
                        let Ok(jid) = jid.parse() else { return };
                        match rz_client::send_sticker(&client, &jid, &webp).await {
                            Ok(id) => {
                                tracing::info!("figurinha enviada {id}");
                                let _ = client
                                    .store()
                                    .message_set_media_path(&id, &path.to_string_lossy());
                                let _ = notice.send("reload-chat".to_string());
                            }
                            Err(e) => {
                                tracing::warn!("falha figurinha: {e}");
                                let _ = notice.send(format!("falha figurinha: {e}"));
                            }
                        }
                    });
                }
                Err(e) => {
                    let _ = notice.send(e);
                }
            },
        );
    });

    let cc_st2 = Arc::clone(&current_chat);
    let client_st2 = client.clone();
    let rt_st2 = rt_handle.clone();
    let notice_st2 = notice_tx.clone();
    let md_sp = media_dir.clone();
    app.on_sticker_pick_new(move || {
        let jid = cc_st2.lock().unwrap().clone();
        if jid.is_empty() {
            return;
        }
        let client = client_st2.clone();
        let rt = rt_st2.clone();
        let notice = notice_st2.clone();
        let md_sp_inner = md_sp.clone();
        std::thread::spawn(move || {
            let Some(path) = rfd::FileDialog::new()
                .set_title("Escolher imagem para figurinha")
                .add_filter("Imagens", &["png", "webp", "jpg", "jpeg"])
                .pick_file()
            else {
                return;
            };
            match media_io::image_to_webp_sticker(&md_sp_inner, &path) {
                Ok(webp) => {
                    rt.spawn(async move {
                        let Ok(jid) = jid.parse() else { return };
                        match rz_client::send_sticker(&client, &jid, &webp).await {
                            Ok(id) => {
                                tracing::info!("nova figurinha enviada {id}");
                                let local = path.to_string_lossy().into_owned();
                                let _ = client.store().message_set_media_path(&id, &local);
                                let _ = notice.send("reload-chat".to_string());
                            }
                            Err(e) => {
                                let _ = notice.send(format!("falha figurinha: {e}"));
                            }
                        }
                    });
                }
                Err(e) => {
                    let _ = notice.send(e);
                }
            }
        });
    });

    // timer da UI: processa eventos do cliente + recarrega lista quando suja
    let store_ui = Arc::clone(&store);
    let mut dirty_chats = true;
    let mut presence_until: Option<std::time::Instant> = None;
    let mut toast_until: Option<std::time::Instant> = None;
    let paired = client.is_paired();
    app.set_needs_pairing(!paired);
    let weak3 = weak.clone();
    let client_timer = client.clone();
    let rt_timer = rt_handle.clone();
    let cfg_timer = Arc::clone(&settings);
    let mp_timer = Arc::clone(&media_player);
    let rec_timer = Arc::clone(&recorder);
    let cam_timer = Arc::clone(&camera_stream);
    let pg_timer = Arc::clone(&pending_gifs);
    let gm_timer = Arc::clone(&group_members_cache);
    let pr_timer = Arc::clone(&pending_release);
    let tray_timer = tray_handle.clone();
    let timer = slint::Timer::default();
    let fast_timer = slint::Timer::default();
    let cc_init = Arc::clone(&current_chat);
    let mut is_connected = false;

    // Timer rápido (~15 fps): atualiza viewfinder da câmera ao vivo e animação da onda de áudio
    let weak_fast = weak.clone();
    fast_timer.start(
        slint::TimerMode::Repeated,
        std::time::Duration::from_millis(66),
        move || {
            let Some(app) = weak_fast.upgrade() else {
                return;
            };
            if let Ok(guard) = cam_timer.lock() {
                if let Some(stream) = guard.as_ref() {
                    if let Some(img) = stream.latest_image() {
                        app.set_camera_preview_image(img);
                        app.set_camera_has_frame(true);
                    }
                }
            }
            if let Ok(mut mp) = mp_timer.lock() {
                if mp.is_playing() {
                    match mp.poll_state() {
                        Some((progress, label)) => {
                            app.set_playing_progress(progress);
                            app.set_playing_time(SharedString::from(label));
                        }
                        None => {
                            app.set_playing_msg_id(SharedString::from(""));
                            app.set_playing_progress(0.0);
                            app.set_playing_time(SharedString::from(""));
                        }
                    }
                }
            }
        },
    );

    let md_timer = media_dir.clone();
    timer.start(
        slint::TimerMode::Repeated,
        std::time::Duration::from_millis(400),
        move || {
            let Some(app) = weak3.upgrade() else { return };
            while let Ok(cmd) = tray_rx.try_recv() {
                match cmd {
                    tray::TrayCommand::Show => {
                        let _ = app.show();
                        app.window().with_winit_window(|w| {
                            w.set_minimized(false);
                            w.focus_window();
                        });
                    }
                    tray::TrayCommand::Quit => {
                        let _ = slint::quit_event_loop();
                        return;
                    }
                }
            }
            if let Some(r) = rec_timer.lock().unwrap().as_ref() {
                let s = r.elapsed_secs();
                app.set_recording_duration(SharedString::from(format!(
                    "{:02}:{:02}",
                    s / 60,
                    s % 60
                )));
            }
            if let Some(deadline) = presence_until {
                if std::time::Instant::now() >= deadline {
                    presence_until = None;
                    app.set_presence_text(SharedString::from(""));
                }
            }
            if let Some(deadline) = toast_until {
                if std::time::Instant::now() >= deadline {
                    toast_until = None;
                    app.set_toast_text(SharedString::from(""));
                }
            }
            while let Ok(note) = notice_rx.try_recv() {
                if note == "reload-chat" {
                    // envio confirmado: mostra a mensagem na hora em vez de
                    // esperar a cópia DSM voltar do servidor
                    let cur = current_chat.lock().unwrap().clone();
                    if !cur.is_empty() {
                        load_messages_into(&app, &store_ui, &md_timer, &cur);
                    }
                    dirty_chats = true;
                } else if note == "camera-close" {
                    app.set_camera_preview_open(false);
                    app.set_camera_captured(false);
                    app.set_camera_has_frame(false);
                } else if note == "gif-results" {
                    app.set_gif_loading(false);
                    if let Some(res) = pg_timer.lock().unwrap().take() {
                        match res {
                            Ok(list) => {
                                let items: Vec<GifItem> = list
                                    .into_iter()
                                    .filter_map(|g| {
                                        let thumb =
                                            slint::Image::load_from_path(&g.thumb_path).ok()?;
                                        Some(GifItem {
                                            mp4_url: SharedString::from(g.mp4_url),
                                            thumb,
                                            title: SharedString::from(g.title),
                                        })
                                    })
                                    .collect();
                                if items.is_empty() {
                                    app.set_gif_status(SharedString::from("Nenhum GIF encontrado"));
                                }
                                app.set_gif_results(ModelRc::new(VecModel::from(items)));
                            }
                            Err(e) => {
                                app.set_gif_status(SharedString::from(e));
                                app.set_gif_results(ModelRc::new(VecModel::from(
                                    Vec::<GifItem>::new(),
                                )));
                            }
                        }
                    }
                } else if let Some(msg) = note.strip_prefix("profile-feedback:") {
                    app.set_my_profile_feedback(SharedString::from(msg));
                    load_my_profile(&app, &client_timer, &store_ui);
                } else if let Some(msg) = note.strip_prefix("forward-ok:") {
                    app.set_forward_status(SharedString::from(msg));
                } else if let Some(msg) = note.strip_prefix("group-feedback:") {
                    app.set_group_feedback(SharedString::from(msg));
                } else if note == "group-members" {
                    let cur = current_chat.lock().unwrap().clone();
                    apply_group_members_to_ui(&app, &gm_timer, &cur);
                } else if note == "group-renamed" {
                    let cur = current_chat.lock().unwrap().clone();
                    if !cur.is_empty() {
                        set_current_chat_header(&app, &store_ui, &cur);
                    }
                    app.set_group_feedback(SharedString::from("Nome do grupo atualizado!"));
                    dirty_chats = true;
                } else if note == "reload-stories" {
                    reload_stories(&app, &client_timer, &store_ui, None);
                } else if note == "update-found" {
                    app.set_update_busy(false);
                    if let Some(rel) = pr_timer.lock().unwrap().clone() {
                        app.set_update_available(true);
                        app.set_update_version(SharedString::from(rel.version.as_str()));
                        app.set_update_notes(SharedString::from(rel.notes.as_str()));
                        app.set_update_status(SharedString::from(format!(
                            "Nova versão v{} disponível no GitHub Releases.",
                            rel.version
                        )));
                        app.set_update_modal_open(true);
                    }
                } else if let Some(msg) = note.strip_prefix("update-none:") {
                    app.set_update_busy(false);
                    app.set_update_available(false);
                    app.set_update_status(SharedString::from(msg));
                } else if let Some(msg) = note.strip_prefix("update-installed:") {
                    app.set_update_busy(false);
                    app.set_update_available(false);
                    app.set_update_status(SharedString::from(msg));
                    app.set_toast_text(SharedString::from(
                        "Atualização instalada — reinicie o Pulso",
                    ));
                    toast_until =
                        Some(std::time::Instant::now() + std::time::Duration::from_secs(4));
                } else if let Some(msg) = note.strip_prefix("update-err:") {
                    app.set_update_busy(false);
                    app.set_update_status(SharedString::from(msg));
                } else if let Some(msg) = note.strip_prefix("toast:") {
                    app.set_toast_text(SharedString::from(msg));
                    toast_until =
                        Some(std::time::Instant::now() + std::time::Duration::from_secs(2));
                } else {
                    app.set_status_text(SharedString::from(note));
                }
            }
            while let Ok(ev) = ev_rx.try_recv() {
                match ev {
                    Event::QrCode(qr) => {
                        if let Some(img) = qr_image(&qr) {
                            app.set_qr_image(img);
                            app.set_has_qr(true);
                        }
                        app.set_needs_pairing(true);
                    }
                    Event::PairSuccess { jid } => {
                        app.set_status_text(SharedString::from(format!("pareado: {jid}")));
                        app.set_needs_pairing(false);
                        dirty_chats = true;
                    }
                    Event::Connected => {
                        app.set_connected(true);
                        app.set_needs_pairing(false);
                        app.set_status_text(SharedString::from("conectado"));
                        dirty_chats = true;
                        is_connected = true;
                        load_my_profile(&app, &client_timer, &store_ui);
                        if let Some(own_jid) = client_timer.device().jid {
                            let own = own_jid
                                .parse::<rz_client::Jid>()
                                .map(|p| p.to_non_ad().to_string())
                                .unwrap_or(own_jid);
                            let c = client_timer.clone();
                            rt_timer.spawn(async move {
                                rz_client::avatar::fetch_profile_picture_bg(&c, &own);
                            });
                        }
                    }
                    Event::Disconnected { reason } => {
                        app.set_connected(false);
                        app.set_status_text(SharedString::from(format!("desconectado: {reason}")));
                        is_connected = false;
                    }
                    Event::LoggedOut => {
                        app.set_connected(false);
                        app.set_needs_pairing(true);
                        app.set_status_text(SharedString::from("sessão revogada — pareie de novo"));
                    }
                    Event::Message(msg) => {
                        dirty_chats = true;
                        let cur = current_chat.lock().unwrap().clone();
                        let cfg_snap = cfg_timer.lock().unwrap().clone();
                        if cur == msg.chat {
                            load_messages_into(&app, &store_ui, &md_timer, &cur);
                            // conversa aberta: não vira badge e já sai lida (se habilitado)
                            if !msg.from_me {
                                let _ = store_ui.chat_set_unread(&cur, 0);
                                if cfg_snap.send_read_receipts {
                                    let client = client_timer.clone();
                                    let chat = cur.clone();
                                    let mid = msg.id.clone();
                                    rt_timer.spawn(async move {
                                        if let Ok(j) = chat.parse() {
                                            let _ =
                                                send_read_receipt(&client, &j, &[mid], None).await;
                                        }
                                    });
                                }
                            }
                        }
                        // notificação desktop só faz sentido para outras
                        // conversas — a aberta já está na tela do usuário
                        if !msg.from_me && cur != msg.chat && cfg_snap.notifications_enabled {
                            notify(&msg, &store_ui, cfg_snap.notifications_preview);
                        }
                    }
                    Event::HistorySyncProgress { total, .. } => {
                        dirty_chats = true;
                        app.set_status_text(SharedString::from(format!(
                            "sincronizando histórico… {total}%"
                        )));
                    }
                    Event::OfflineSyncCompleted { .. } => {
                        dirty_chats = true;
                    }
                    Event::MediaReady { chat, .. } => {
                        let cur = current_chat.lock().unwrap().clone();
                        if cur == chat {
                            load_messages_into(&app, &store_ui, &md_timer, &cur);
                        }
                    }
                    Event::AvatarReady { chat, .. } => {
                        dirty_chats = true;
                        load_my_profile(&app, &client_timer, &store_ui);
                        let cur = current_chat.lock().unwrap().clone();
                        if cur == chat {
                            set_current_chat_header(&app, &store_ui, &cur);
                        }
                    }
                    Event::IdentityChanged { address } => {
                        tracing::warn!("código de segurança mudou para {address}");
                        if AppSettings::load(&store_ui).notifications_enabled {
                            let _ = notify_rust::Notification::new()
                                .summary("Pulso — Segurança")
                                .body(&format!(
                                    "A chave de criptografia de {address} mudou. Verifique o código de segurança se não esperava esta alteração."
                                ))
                                .show();
                        }
                    }
                    Event::AppStateSynced => {
                        reload_chats(&app, &store_ui, &ui_filter());
                        let cur = current_chat.lock().unwrap().clone();
                        if !cur.is_empty() {
                            load_messages_into(&app, &store_ui, &md_timer, &cur);
                        }
                    }
                    Event::Presence { chat, state, .. } => {
                        let cur = current_chat.lock().unwrap().clone();
                        if cur == chat {
                            let (label, timeout) = match state.as_str() {
                                "composing" => ("digitando…", true),
                                "recording" => ("gravando áudio…", true),
                                "available" => ("online", false),
                                _ => ("", false),
                            };
                            app.set_presence_text(SharedString::from(label));
                            presence_until = if timeout {
                                Some(std::time::Instant::now() + std::time::Duration::from_secs(10))
                            } else {
                                None
                            };
                        }
                    }
                    Event::Receipt { chat, .. }
                    | Event::Reaction { chat, .. }
                    | Event::MessageRevoked { chat, .. }
                    | Event::MessageEdited { chat, .. } => {
                        let cur = current_chat.lock().unwrap().clone();
                        if cur == chat {
                            load_messages_into(&app, &store_ui, &md_timer, &cur);
                        }
                        reload_chats(&app, &store_ui, &ui_filter());
                    }
                    _ => {}
                }
            }
            if dirty_chats {
                dirty_chats = false;
                reload_chats(&app, &store_ui, &ui_filter());
                tray_timer.set_unread(app.get_total_unread());
                // avatares faltando: fetch em background, uma vez por chat.
                // o spawn interno precisa do runtime — a thread da UI não tem
                if is_connected {
                    if let Ok(chats) = store_ui.chats() {
                        for (jid, _, _, _) in chats {
                            let client = client_timer.clone();
                            rt_timer.spawn(async move {
                                rz_client::avatar::fetch_profile_picture_bg(&client, &jid);
                            });
                        }
                    }
                }
            }
        },
    );

    // carga inicial — perfil próprio, stories e última conversa
    load_my_profile(&app, &client, &store);
    reload_stories(&app, &client, &store, None);
    let reopen_last = settings.lock().unwrap().reopen_last_chat;
    reload_chats(&app, &store, "");
    if reopen_last {
        if let Ok(Some(last)) = store.kv_get("ui:last_chat") {
            if let Ok(last) = String::from_utf8(last) {
                if !last.is_empty() {
                    *cc_init.lock().unwrap() = last.clone();
                    load_messages_into(&app, &store, &media_dir, &last);
                    set_current_chat_header(&app, &store, &last);
                    if last.ends_with("@g.us") {
                        let c = client.clone();
                        let s = Arc::clone(&store);
                        let gm = Arc::clone(&group_members_cache);
                        let n = notice_tx.clone();
                        let l = last.clone();
                        rt_handle.spawn(async move {
                            if let Ok(gjid) = l.parse::<rz_client::Jid>() {
                                if let Ok(members) = rz_client::group_members(&c, &gjid).await {
                                    let names = resolve_member_names(&c, &s, &members);
                                    gm.lock().unwrap().insert(l, names);
                                    let _ = n.send("group-members".to_string());
                                }
                            }
                        });
                    }
                }
            }
        }
    }
    app.show()?;
    slint::run_event_loop_until_quit()?;
    Ok(())
}

/// copia texto para a área de transferência via wl-copy (wayland) ou
/// xclip (x11) — falha silenciosa: o app não depende de nenhum dos dois
fn copy_to_clipboard(text: &str) {
    use std::io::Write;
    use std::process::{Command, Stdio};
    let text = text.to_string();
    std::thread::spawn(move || {
        let try_one = |prog: &str, args: &[&str]| -> bool {
            let Ok(mut child) = Command::new(prog)
                .args(args)
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
            else {
                return false;
            };
            if let Some(mut stdin) = child.stdin.take() {
                if stdin.write_all(text.as_bytes()).is_err() {
                    return false;
                }
            }
            child.wait().map(|s| s.success()).unwrap_or(false)
        };
        if !try_one("wl-copy", &[])
            && !try_one("xclip", &["-selection", "clipboard"])
            && !try_one("xsel", &["--clipboard", "--input"])
        {
            tracing::warn!("não foi possível copiar: nem wl-copy, xclip nem xsel disponíveis");
        }
    });
}

fn notify(msg: &rz_client::IncomingMessage, store: &Store, show_preview: bool) {
    let body = if show_preview {
        msg.text
            .clone()
            .unwrap_or_else(|| format!("[{}]", kind_label(&msg.content_type)))
    } else {
        "Nova mensagem".to_string()
    };
    // nome do contato quando conhecido; em grupos, nome de quem enviou
    let fallback = msg
        .sender
        .split('@')
        .next()
        .unwrap_or(&msg.sender)
        .to_string();
    // sender pode vir com sufixo de device no user ("123:5@lid") —
    // normaliza para a forma sem device, que é como os chats são indexados
    let sender_canonical = match msg.sender.split_once('@') {
        Some((user, server)) => format!("{}@{}", user.split(':').next().unwrap_or(user), server),
        None => msg.sender.clone(),
    };
    let summary = store
        .chat_name(&sender_canonical)
        .ok()
        .flatten()
        .or_else(|| store.chat_name(&msg.chat).ok().flatten())
        .unwrap_or(fallback);
    let _ = notify_rust::Notification::new()
        .summary(&summary)
        .body(&body)
        .appname("Pulso")
        .show();
}

fn avatar_image(store: &Store, jid: &str) -> (slint::Image, bool) {
    let try_load = |target: &str| {
        store
            .kv_get(&format!("avatar:{target}"))
            .ok()
            .flatten()
            .and_then(|b| String::from_utf8(b).ok())
            .and_then(|p| slint::Image::load_from_path(std::path::Path::new(&p)).ok())
    };
    if let Some(img) = try_load(jid) {
        return (img, true);
    }
    let (user, server) = split_jid_base(jid);
    let alt = if server == "lid" {
        store
            .pn_for_lid(user)
            .ok()
            .flatten()
            .map(|pn| format!("{pn}@s.whatsapp.net"))
    } else if server == "s.whatsapp.net" {
        store
            .lid_for_pn(user)
            .ok()
            .flatten()
            .map(|lid| format!("{lid}@lid"))
    } else {
        None
    };
    alt.and_then(|a| try_load(&a))
        .map(|img| (img, true))
        .unwrap_or_default()
}

fn split_jid_base(jid: &str) -> (&str, &str) {
    let (user_raw, server) = jid.split_once('@').unwrap_or((jid, ""));
    let user = user_raw.split(':').next().unwrap_or(user_raw);
    (user, server)
}

/// Formata dígitos de um telefone (E.164) para exibição legível.
fn format_phone_number(raw: &str) -> String {
    let digits: String = raw.chars().filter(|c| c.is_ascii_digit()).collect();
    if digits.starts_with("55") && digits.len() == 13 {
        return format!("+55 {} {}-{}", &digits[2..4], &digits[4..9], &digits[9..13]);
    }
    if digits.starts_with("55") && digits.len() == 12 {
        return format!("+55 {} {}-{}", &digits[2..4], &digits[4..8], &digits[8..12]);
    }
    if digits.len() >= 10 && digits.len() <= 15 {
        format!("+{digits}")
    } else if !digits.is_empty() {
        digits
    } else {
        raw.to_string()
    }
}

/// nome de exibição do chat: nome conhecido (inclusive via mapeamento LID↔PN) ou telefone formatado
fn chat_display_name(store: &Store, jid: &str) -> String {
    if let Ok(Some(name)) = store.chat_name(jid) {
        if !name.trim().is_empty() {
            return name;
        }
    }
    let (user, server) = split_jid_base(jid);
    if server == "lid" {
        if let Ok(Some(pn)) = store.pn_for_lid(user) {
            if let Ok(Some(name)) = store.chat_name(&format!("{pn}@s.whatsapp.net")) {
                if !name.trim().is_empty() {
                    return name;
                }
            }
            if let Ok(Some(push)) = store.pushname(&pn) {
                if !push.trim().is_empty() {
                    return push;
                }
            }
            if let Ok(Some(push)) = store.pushname(user) {
                if !push.trim().is_empty() {
                    return push;
                }
            }
            if !pn.is_empty() {
                return format_phone_number(&pn);
            }
        }
        if let Ok(Some(push)) = store.pushname(user) {
            if !push.trim().is_empty() {
                return push;
            }
        }
        return user.to_string();
    }
    if server == "s.whatsapp.net" {
        if let Ok(Some(push)) = store.pushname(user) {
            if !push.trim().is_empty() {
                return push;
            }
        }
        if let Ok(Some(lid)) = store.lid_for_pn(user) {
            if let Ok(Some(name)) = store.chat_name(&format!("{lid}@lid")) {
                if !name.trim().is_empty() {
                    return name;
                }
            }
            if let Ok(Some(push)) = store.pushname(&lid) {
                if !push.trim().is_empty() {
                    return push;
                }
            }
        }
        return format_phone_number(user);
    }
    user.to_string()
}

/// Resolve e formata o número de telefone de um JID.
/// Para JIDs `@lid`, consulta `lid_map` e nunca exibe o LID cru com `+` como se fosse telefone.
fn resolve_phone_display(store: &Store, jid: &str) -> String {
    if jid.ends_with("@g.us") {
        return "Grupo do WhatsApp".into();
    }
    let (user, server) = split_jid_base(jid);
    if server == "lid" {
        return store
            .pn_for_lid(user)
            .ok()
            .flatten()
            .filter(|pn| !pn.trim().is_empty())
            .map(|pn| format_phone_number(&pn))
            .unwrap_or_default();
    }
    format_phone_number(user)
}

/// carrega os dados da nossa própria conta na aba Configurações → Contas e Meu Perfil
fn load_my_profile(app: &AppWindow, client: &Client, store: &Store) {
    let dev = client.device();
    let own_jid = dev
        .jid
        .as_deref()
        .map(|j| {
            j.parse::<rz_client::Jid>()
                .map(|p| p.to_non_ad().to_string())
                .unwrap_or_else(|_| j.to_string())
        })
        .unwrap_or_default();
    let own_user = own_jid.split('@').next().unwrap_or("");
    let own_lid_user = dev
        .lid
        .as_deref()
        .and_then(|l| l.split('@').next())
        .and_then(|u| u.split(':').next())
        .unwrap_or("");

    let phone_display = resolve_phone_display(store, &own_jid);
    let name = store
        .kv_get("pushname")
        .ok()
        .flatten()
        .and_then(|b| String::from_utf8(b).ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            (!own_user.is_empty())
                .then(|| store.pushname(own_user).ok().flatten())
                .flatten()
                .filter(|s| !s.trim().is_empty())
        })
        .or_else(|| {
            (!own_lid_user.is_empty())
                .then(|| store.pushname(own_lid_user).ok().flatten())
                .flatten()
                .filter(|s| !s.trim().is_empty())
        })
        .or_else(|| {
            (!own_jid.is_empty())
                .then(|| store.chat_name(&own_jid).ok().flatten())
                .flatten()
                .filter(|s| !s.trim().is_empty())
        })
        .or_else(|| (!phone_display.is_empty()).then(|| phone_display.clone()))
        .unwrap_or_default();
    let about = store
        .kv_get("profile:about")
        .ok()
        .flatten()
        .and_then(|b| String::from_utf8(b).ok())
        .unwrap_or_default();
    app.set_my_name(SharedString::from(name.as_str()));
    app.set_my_about(SharedString::from(about.as_str()));
    app.set_my_initial(SharedString::from(initial_of(&name)));
    app.set_my_phone(SharedString::from(phone_display.as_str()));
    if !own_jid.is_empty() {
        let (av, has_av) = avatar_image(store, &own_jid);
        app.set_my_avatar(av);
        app.set_my_has_avatar(has_av);
    }
}

/// reações rápidas recentes (6 emojis), persistidas em SQLite
fn load_quick_reactions(store: &Store) -> Vec<String> {
    let default = || {
        vec![
            "👍".into(),
            "❤️".into(),
            "😂".into(),
            "😮".into(),
            "😢".into(),
            "🙏".into(),
        ]
    };
    let Some(bytes) = store.kv_get("ui:recent_reactions").ok().flatten() else {
        return default();
    };
    let Ok(list) = serde_json::from_slice::<Vec<String>>(&bytes) else {
        return default();
    };
    if list.len() >= 6 {
        list.into_iter().take(6).collect()
    } else {
        default()
    }
}

fn promote_quick_reaction(store: &Store, emoji: &str) -> Vec<String> {
    let mut list = load_quick_reactions(store);
    list.retain(|e| e != emoji);
    list.insert(0, emoji.to_string());
    list.truncate(6);
    if let Ok(json) = serde_json::to_vec(&list) {
        let _ = store.kv_set("ui:recent_reactions", &json);
    }
    list
}

fn apply_quick_reactions(app: &AppWindow, list: &[String]) {
    let model: Vec<SharedString> = list
        .iter()
        .map(|s| SharedString::from(s.as_str()))
        .collect();
    app.set_quick_reactions(ModelRc::new(VecModel::from(model)));
}

/// resolve nomes legíveis dos membros de um grupo (pushname / contato / "Você")
fn resolve_member_names(client: &Client, store: &Store, members: &[rz_client::Jid]) -> Vec<String> {
    let own_user = client
        .device()
        .jid
        .as_deref()
        .and_then(|j| j.split('@').next())
        .and_then(|u| u.split(':').next())
        .unwrap_or("")
        .to_string();
    let own_lid = client
        .device()
        .lid
        .as_deref()
        .and_then(|j| j.split('@').next())
        .and_then(|u| u.split(':').next())
        .unwrap_or("")
        .to_string();

    let mut names = Vec::with_capacity(members.len());
    for m in members {
        let user = m.user.as_str();
        if (!own_user.is_empty() && user == own_user) || (!own_lid.is_empty() && user == own_lid) {
            names.push("Você".to_string());
            continue;
        }
        let pn = if m.is_lid() {
            store.pn_for_lid(user).ok().flatten()
        } else {
            None
        };
        let lookup = pn.as_deref().unwrap_or(user);
        let display = store
            .chat_name(&format!("{lookup}@s.whatsapp.net"))
            .ok()
            .flatten()
            .or_else(|| store.pushname(lookup).ok().flatten())
            .or_else(|| store.pushname(user).ok().flatten())
            .unwrap_or_else(|| {
                let phone = resolve_phone_display(store, &m.to_non_ad().to_string());
                if phone.is_empty() {
                    user.to_string()
                } else {
                    phone
                }
            });
        names.push(display);
    }
    names
}

fn apply_group_members_to_ui(
    app: &AppWindow,
    cache: &std::sync::Mutex<std::collections::HashMap<String, Vec<String>>>,
    chat_jid: &str,
) {
    if !chat_jid.ends_with("@g.us") {
        app.set_group_members(ModelRc::new(VecModel::from(Vec::<SharedString>::new())));
        app.set_group_members_preview(SharedString::from(""));
        return;
    }
    let list = cache
        .lock()
        .unwrap()
        .get(chat_jid)
        .cloned()
        .unwrap_or_default();
    let preview = if list.is_empty() {
        String::new()
    } else if list.len() <= 4 {
        list.join(", ")
    } else {
        format!("{}, +{}", list[..4].join(", "), list.len() - 4)
    };
    let model: Vec<SharedString> = list
        .iter()
        .map(|s| SharedString::from(s.as_str()))
        .collect();
    app.set_group_members(ModelRc::new(VecModel::from(model)));
    app.set_group_members_preview(SharedString::from(preview));
}

const STORY_TTL_SECS: i64 = 24 * 60 * 60;

/// Status (Stories) do WhatsApp expiram em 24 horas e ignoram entradas revogadas/ocultas.
fn is_story_active(ts: i64, kind: &str, now_ts: i64) -> bool {
    if kind == "revoked" || kind == "hidden" || ts <= 0 {
        return false;
    }
    now_ts.saturating_sub(ts) < STORY_TTL_SECS
}

/// carrega Status / Stories recebidos (`status@broadcast`) agrupados por autor
fn reload_stories(app: &AppWindow, client: &Client, store: &Store, selected_author: Option<&str>) {
    let now_ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let own_jid = client
        .device()
        .jid
        .map(|j| {
            j.parse::<rz_client::Jid>()
                .map(|p| p.to_non_ad().to_string())
                .unwrap_or(j)
        })
        .unwrap_or_else(|| "me@s.whatsapp.net".into());
    app.set_my_story_jid(SharedString::from(own_jid.as_str()));

    let msgs = store
        .messages_for_chat("status@broadcast", 200, None)
        .unwrap_or_default();
    let mut grouped: std::collections::BTreeMap<String, Vec<rz_store::StoredMessage>> =
        std::collections::BTreeMap::new();
    let mut latest_ts: std::collections::HashMap<String, i64> = std::collections::HashMap::new();
    for m in msgs {
        if !is_story_active(m.ts, &m.kind, now_ts) {
            continue;
        }
        let canonical = if m.from_me {
            own_jid.clone()
        } else {
            match m.sender.split_once('@') {
                Some((u, s)) => format!("{}@{}", u.split(':').next().unwrap_or(u), s),
                None => m.sender.clone(),
            }
        };
        let entry = latest_ts.entry(canonical.clone()).or_insert(0);
        if m.ts > *entry {
            *entry = m.ts;
        }
        grouped.entry(canonical).or_default().push(m);
    }

    // "Meu status" fica separado no topo da sidebar
    let my_count = grouped.get(&own_jid).map(|v| v.len() as i32).unwrap_or(0);
    let my_time = latest_ts
        .get(&own_jid)
        .copied()
        .map(fmt_chat_ts)
        .unwrap_or_default();
    app.set_my_story_count(my_count);
    app.set_my_story_time(SharedString::from(my_time));

    let mut authors_vec: Vec<(i64, StoryAuthor)> = grouped
        .iter()
        .filter(|(jid, _)| *jid != &own_jid)
        .map(|(jid, list)| {
            let name = chat_display_name(store, jid);
            let ts = latest_ts.get(jid).copied().unwrap_or(0);
            let (avatar, has_avatar) = avatar_image(store, jid);
            (
                ts,
                StoryAuthor {
                    jid: SharedString::from(jid.as_str()),
                    name: SharedString::from(name.as_str()),
                    initial: SharedString::from(initial_of(&name)),
                    color_index: avatar_color_index(jid),
                    avatar,
                    has_avatar,
                    count: list.len() as i32,
                    latest_time: SharedString::from(fmt_chat_ts(ts)),
                },
            )
        })
        .collect();
    authors_vec.sort_by_key(|(ts, _)| -*ts);
    let authors: Vec<StoryAuthor> = authors_vec.into_iter().map(|(_, a)| a).collect();

    let chosen = selected_author
        .map(|s| s.to_string())
        .or_else(|| {
            let cur = app.get_selected_story_author().to_string();
            if !cur.is_empty() && grouped.contains_key(&cur) {
                Some(cur)
            } else if my_count > 0 {
                Some(own_jid.clone())
            } else {
                authors.first().map(|a| a.jid.to_string())
            }
        })
        .unwrap_or_default();

    let mut entries = Vec::new();
    if let Some(mut list) = grouped.remove(&chosen) {
        list.reverse();
        let author_name = if chosen == own_jid {
            "Meu status".to_string()
        } else {
            chat_display_name(store, &chosen)
        };
        for m in list {
            let img_path = if m.kind == "video" {
                let tp = client.media_dir().join(format!("{}.thumb.jpg", m.msg_id));
                tp.exists().then(|| tp.to_string_lossy().into_owned())
            } else if m.kind == "image" || m.kind == "sticker" {
                m.media_path.clone()
            } else {
                None
            };
            let (media, has_media) = img_path
                .as_ref()
                .and_then(|p| slint::Image::load_from_path(std::path::Path::new(p)).ok())
                .map(|i| (i, true))
                .unwrap_or_default();
            entries.push(StoryEntry {
                msg_id: SharedString::from(m.msg_id.as_str()),
                author_name: SharedString::from(author_name.as_str()),
                timestamp: SharedString::from(fmt_time(m.ts)),
                text: SharedString::from(m.body.unwrap_or_default()),
                kind: SharedString::from(m.kind.as_str()),
                media,
                has_media,
                media_path: SharedString::from(m.media_path.unwrap_or_default()),
            });
        }
    }

    app.set_story_authors(ModelRc::new(VecModel::from(authors)));
    app.set_selected_story_author(SharedString::from(chosen));
    app.set_story_index(0);
    app.set_story_entries(ModelRc::new(VecModel::from(entries)));
}

/// cabeçalho da conversa: nome + avatar circular (foto ou inicial) + dados do perfil + pin
fn set_current_chat_header(app: &AppWindow, store: &Store, jid: &str) {
    let name = chat_display_name(store, jid);
    app.set_current_chat_name(SharedString::from(&*name));
    app.set_current_chat_jid(SharedString::from(jid));
    app.set_current_chat_initial(SharedString::from(initial_of(&name)));
    app.set_current_chat_color_index(avatar_color_index(jid));
    app.set_current_chat_is_group(jid.ends_with("@g.us"));
    app.set_group_edit_name(SharedString::from(&*name));
    app.set_profile_phone(SharedString::from(resolve_phone_display(store, jid)));
    let (avatar, has_avatar) = avatar_image(store, jid);
    app.set_current_chat_avatar(avatar);
    app.set_current_chat_has_avatar(has_avatar);

    // carrega mensagem fixada no topo desta conversa (se houver)
    if let Ok(Some(bytes)) = store.kv_get(&format!("pin:{jid}")) {
        if let Ok(text) = String::from_utf8(bytes) {
            if let Some((mid, preview)) = text.split_once('\n') {
                app.set_pinned_msg_id(SharedString::from(mid));
                app.set_pinned_text(SharedString::from(preview));
                return;
            }
        }
    }
    app.set_pinned_msg_id(SharedString::from(""));
    app.set_pinned_text(SharedString::from(""));
}

fn reload_chats(app: &AppWindow, store: &Store, filter: &str) {
    let (chats, total_unread) = load_chats(store, filter, ui_chat_filter());
    let model = VecModel::from_iter(chats.iter().map(|c| {
        let (avatar, has_avatar) = avatar_image(store, &c.jid);
        ChatItem {
            jid: SharedString::from(&*c.jid),
            name: SharedString::from(&*c.name),
            initial: SharedString::from(initial_of(&c.name)),
            preview: SharedString::from(&*c.preview),
            timestamp: SharedString::from(fmt_chat_ts(c.ts)),
            unread: c.unread,
            is_group: c.jid.ends_with("@g.us"),
            avatar,
            has_avatar,
            color_index: avatar_color_index(&c.jid),
            last_from_me: c.last_from_me,
            last_status: SharedString::from(&*c.last_status),
        }
    }));
    app.set_chats(ModelRc::new(model));
    app.set_total_unread(total_unread);
}

/// Agrega o mapa remetente→emoji para exibição: emojis únicos, com
/// contador quando mais de uma pessoa usou o mesmo (estilo WhatsApp).
/// Linhas antigas guardavam o emoji cru — tratadas como reação única.
fn aggregate_reactions(raw: Option<&str>) -> String {
    let Some(raw) = raw else { return String::new() };
    let map: Option<std::collections::BTreeMap<String, String>> = serde_json::from_str(raw).ok();
    let emojis: Vec<String> = match map {
        Some(m) => m.into_values().collect(),
        None if !raw.is_empty() => vec![raw.to_string()],
        None => return String::new(),
    };
    let mut order: Vec<String> = Vec::new();
    let mut counts: std::collections::BTreeMap<String, usize> = std::collections::BTreeMap::new();
    for e in emojis {
        if !counts.contains_key(&e) {
            order.push(e.clone());
        }
        *counts.entry(e).or_insert(0) += 1;
    }
    order
        .iter()
        .map(|e| {
            let n = counts.get(e).copied().unwrap_or(0);
            if n > 1 {
                format!("{e}{n}")
            } else {
                e.clone()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn load_messages_into(app: &AppWindow, store: &Store, media_dir: &std::path::Path, chat_jid: &str) {
    let mut msgs = store
        .messages_for_chat(chat_jid, 200, None)
        .unwrap_or_default();
    msgs.reverse(); // o banco vem em ordem decrescente

    // estatísticas e mídias recentes para o painel de perfil do contato/grupo
    let msg_count = msgs.len() as i32;
    let media_count = msgs
        .iter()
        .filter(|m| m.kind != "text" && m.kind != "revoked")
        .count() as i32;
    let recent_media: Vec<slint::Image> = msgs
        .iter()
        .rev()
        .filter(|m| m.kind == "image" || m.kind == "sticker")
        .filter_map(|m| m.media_path.as_deref())
        .filter_map(|p| slint::Image::load_from_path(std::path::Path::new(p)).ok())
        .take(8)
        .collect();
    app.set_profile_msg_count(msg_count);
    app.set_profile_media_count(media_count);
    app.set_profile_media(ModelRc::new(VecModel::from(recent_media)));
    let is_group = chat_jid.ends_with("@g.us");
    let model = VecModel::from_iter(msgs.iter().enumerate().map(|(i, m)| {
        let prev = i.checked_sub(1).map(|p| &msgs[p]);
        let new_day = prev.is_none_or(|p| !same_local_day(p.ts, m.ts));
        let date_label = if new_day {
            day_label(m.ts)
        } else {
            String::new()
        };
        let first_in_group =
            new_day || prev.is_none_or(|p| p.from_me != m.from_me || p.sender != m.sender);
        let sender_display = if m.from_me || !is_group {
            String::new()
        } else {
            // sender vem "user[:device]@server" — em contas LID o user é
            // o lid e o pushname está indexado pelo PN: converte antes
            let (user_part, server) = m
                .sender
                .split_once('@')
                .map(|(u, s)| (u.split(':').next().unwrap_or(u), s))
                .unwrap_or((m.sender.as_str(), ""));
            let pn;
            let lookup = if server == "lid" {
                pn = store.pn_for_lid(user_part).ok().flatten();
                pn.as_deref().unwrap_or(user_part)
            } else {
                user_part
            };
            store
                .pushname(lookup)
                .ok()
                .flatten()
                .or_else(|| store.pushname(user_part).ok().flatten())
                .unwrap_or_else(|| lookup.to_string())
        };
        let thumb_path;
        let image_source = if m.kind == "video" || m.kind == "gif" {
            thumb_path = media_dir.join(format!("{}.thumb.jpg", m.msg_id));
            if thumb_path.exists() {
                Some(thumb_path.to_string_lossy().into_owned())
            } else {
                None
            }
        } else if m.kind == "image" || m.kind == "sticker" {
            m.media_path.clone()
        } else {
            None
        };
        let (media, has_media) = image_source
            .as_ref()
            .and_then(|p| slint::Image::load_from_path(std::path::Path::new(p)).ok())
            .map(|img| (img, true))
            .unwrap_or_default();
        let (audio_duration, waveform_vec) =
            if (m.kind == "audio" || m.kind == "ptt") && m.media_path.is_some() {
                let p = m.media_path.as_deref().unwrap_or("");
                let meta = media_io::probe_audio_meta(p);
                (meta.duration_label, meta.waveform)
            } else {
                (String::new(), Vec::new())
            };
        let quoted_text = match (&m.quoted_body, &m.quoted_id) {
            (Some(b), _) if !b.is_empty() => b.clone(),
            (None, Some(qid)) => store
                .message_by_id(qid)
                .ok()
                .flatten()
                .and_then(|q| q.body)
                .unwrap_or_default(),
            _ => String::new(),
        };
        let (contact_name, contact_phone) = if m.kind == "contact" {
            parse_contact_body(m.body.as_deref().unwrap_or(""))
        } else {
            (String::new(), String::new())
        };
        MessageItem {
            msg_id: SharedString::from(&*m.msg_id),
            sender_name: SharedString::from(sender_display),
            quoted_text: SharedString::from(quoted_text),
            reaction: SharedString::from(aggregate_reactions(m.reactions.as_deref())),
            text: SharedString::from(if m.kind == "revoked" {
                "🚫 mensagem apagada".to_string()
            } else {
                m.body.clone().unwrap_or_default()
            }),
            timestamp: SharedString::from(fmt_time(m.ts)),
            from_me: m.from_me,
            kind: SharedString::from(&*m.kind),
            kind_label: SharedString::from(kind_label(&m.kind).as_ref()),
            status: SharedString::from(&*m.status),
            media,
            has_media,
            media_path: SharedString::from(m.media_path.clone().unwrap_or_default()),
            date_label: SharedString::from(date_label),
            first_in_group,
            audio_duration: SharedString::from(audio_duration),
            waveform: ModelRc::new(VecModel::from(waveform_vec)),
            selected: false,
            contact_name: SharedString::from(contact_name),
            contact_phone: SharedString::from(contact_phone),
            is_search_match: false,
        }
    }));
    app.set_messages(ModelRc::new(model));
}

fn build_contact_items(store: &Store, query: &str, limit: usize) -> ModelRc<ContactItem> {
    let items: Vec<ContactItem> = store
        .search_contacts(query, limit)
        .unwrap_or_default()
        .into_iter()
        .map(|(jid, name)| {
            let phone = resolve_phone_display(store, &jid);
            ContactItem {
                initial: SharedString::from(initial_of(&name)),
                color_index: avatar_color_index(&jid),
                jid: SharedString::from(jid),
                name: SharedString::from(name),
                phone: SharedString::from(phone),
            }
        })
        .collect();
    ModelRc::new(VecModel::from(items))
}

fn update_global_search_results(app: &AppWindow, store: &Store, query: &str) {
    use slint::Model;
    let q = query.trim();
    if q.is_empty() {
        app.set_search_contacts(ModelRc::new(VecModel::from(Vec::<ContactItem>::new())));
        app.set_search_messages(ModelRc::new(VecModel::from(Vec::<SearchMsgItem>::new())));
        return;
    }

    // Evita repetir contatos que já estão na lista filtrada de conversas acima
    let existing: std::collections::HashSet<String> = {
        let model = app.get_chats();
        (0..model.row_count())
            .filter_map(|i| model.row_data(i).map(|c| c.jid.to_string()))
            .collect()
    };

    let contacts: Vec<ContactItem> = store
        .search_contacts(q, 20)
        .unwrap_or_default()
        .into_iter()
        .filter(|(jid, _)| !existing.contains(jid))
        .map(|(jid, name)| ContactItem {
            initial: SharedString::from(initial_of(&name)),
            color_index: avatar_color_index(&jid),
            phone: SharedString::from(resolve_phone_display(store, &jid)),
            jid: SharedString::from(jid),
            name: SharedString::from(name),
        })
        .collect();
    app.set_search_contacts(ModelRc::new(VecModel::from(contacts)));

    let msgs: Vec<SearchMsgItem> = if q.chars().count() >= 2 {
        store
            .search_messages(q, 25)
            .unwrap_or_default()
            .into_iter()
            .map(|m| {
                let cname = chat_display_name(store, &m.chat_jid);
                let snippet: String = preview_text(&m.kind, m.body.as_deref())
                    .chars()
                    .take(70)
                    .collect();
                SearchMsgItem {
                    chat_jid: SharedString::from(m.chat_jid),
                    chat_name: SharedString::from(cname),
                    msg_id: SharedString::from(m.msg_id),
                    snippet: SharedString::from(snippet),
                    timestamp: SharedString::from(fmt_chat_ts(m.ts)),
                }
            })
            .collect()
    } else {
        Vec::new()
    };
    app.set_search_messages(ModelRc::new(VecModel::from(msgs)));
}

fn sync_search_match_flags(app: &AppWindow, match_ids: &[String]) {
    use slint::Model;
    let model = app.get_messages();
    for i in 0..model.row_count() {
        if let Some(mut item) = model.row_data(i) {
            let want = match_ids.iter().any(|id| id == item.msg_id.as_str());
            if item.is_search_match != want {
                item.is_search_match = want;
                model.set_row_data(i, item);
            }
        }
    }
}

fn forward_banner_text(count: usize) -> String {
    match count {
        0 => "Encaminhar: clique nas mensagens para selecionar".to_string(),
        1 => "Encaminhar: 1 mensagem selecionada — clique em enviar".to_string(),
        n => format!("Encaminhar: {n} mensagens selecionadas — clique em enviar"),
    }
}

fn sync_selected_flags(app: &AppWindow, selected_ids: &[String]) {
    use slint::Model;
    let model = app.get_messages();
    for i in 0..model.row_count() {
        if let Some(mut item) = model.row_data(i) {
            let want = selected_ids.iter().any(|id| id == item.msg_id.as_str());
            if item.selected != want {
                item.selected = want;
                model.set_row_data(i, item);
            }
        }
    }
}

/// Garante que o arquivo de mídia/documento exista localmente; se `current_path`
/// estiver vazio ou não existir em disco, baixa sob demanda a partir do `raw`
/// armazenado no SQLite e atualiza `media_path`.
async fn ensure_local_media(
    client: &Client,
    store: &Store,
    msg_id: &str,
    current_path: &str,
) -> Result<String, String> {
    if !current_path.is_empty() && std::path::Path::new(current_path).exists() {
        return Ok(current_path.to_string());
    }
    let stored = store
        .message_by_id(msg_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "mensagem não encontrada".to_string())?;
    if let Some(p) = stored.media_path.as_deref() {
        if !p.is_empty() && std::path::Path::new(p).exists() {
            return Ok(p.to_string());
        }
    }
    let raw = stored
        .raw
        .ok_or_else(|| "arquivo indisponível para download".to_string())?;
    let downloaded = rz_client::debug_download_media(client, &raw, msg_id)
        .await
        .map_err(|e| e.to_string())?;
    let _ = store.message_set_media_path(msg_id, &downloaded);
    Ok(downloaded)
}

/// Gera um nome de arquivo limpo para o diálogo "Salvar arquivo", preservando
/// a extensão do nome original ou do arquivo baixado em disco.
fn suggest_document_filename(suggested: &str, local_path: &str) -> String {
    let raw = suggested
        .lines()
        .next()
        .unwrap_or("")
        .trim()
        .replace(['/', '\\', '\0'], "_");
    let disk_ext = std::path::Path::new(local_path)
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    if raw.is_empty() {
        return std::path::Path::new(local_path)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("documento")
            .to_string();
    }
    if std::path::Path::new(&raw).extension().is_some() {
        return raw;
    }
    // WhatsApp às vezes guarda "Bb pdf" / "Bb csv" / "Bb ofx" sem o ponto no título
    if let Some((stem, tail)) = raw.rsplit_once(' ') {
        let lower = tail.to_ascii_lowercase();
        if matches!(
            lower.as_str(),
            "pdf" | "csv" | "ofx" | "txt" | "docx" | "xlsx" | "pptx" | "zip" | "json" | "xml"
        ) && !stem.trim().is_empty()
        {
            return format!("{}.{lower}", stem.trim());
        }
    }
    if !disk_ext.is_empty() && disk_ext != "bin" {
        format!("{raw}.{disk_ext}")
    } else {
        raw
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sugere_nome_de_documento_com_extensao() {
        assert_eq!(
            suggest_document_filename("Caixa pdf", "/tmp/abc.pdf"),
            "Caixa.pdf"
        );
        assert_eq!(
            suggest_document_filename("Bb ofx", "/tmp/abc.bin"),
            "Bb.ofx"
        );
        assert_eq!(
            suggest_document_filename("relatorio.csv", "/tmp/abc.csv"),
            "relatorio.csv"
        );
        assert_eq!(
            suggest_document_filename("fatura", "/tmp/abc.pdf"),
            "fatura.pdf"
        );
    }

    #[test]
    fn mesmo_dia_local() {
        let t = 1_760_000_000i64;
        assert!(same_local_day(t, t));
        // 24h depois sempre cai no dia seguinte (mesmo em viradas de horário
        // de verão, que deslocam no máximo 1h)
        assert!(!same_local_day(t, t + 86400));
        assert!(!same_local_day(t, t - 86400));
    }

    #[test]
    fn chat_ts_zero_vazio() {
        assert_eq!(fmt_chat_ts(0), "");
    }

    #[test]
    fn rotulos_de_kind() {
        assert_eq!(kind_label("image"), "Foto");
        assert_eq!(kind_label("ptt"), "Mensagem de voz");
        assert_eq!(kind_label("revoked"), "Mensagem apagada");
        assert_eq!(kind_label("xyz"), "xyz");
    }

    #[test]
    fn inicial_do_nome() {
        assert_eq!(initial_of("Maria Silva"), "M");
        assert_eq!(initial_of("  123"), "1");
        assert_eq!(initial_of(""), "#");
        assert_eq!(initial_of("!!!"), "#");
    }

    #[test]
    fn previa_de_mensagem() {
        assert_eq!(preview_text("text", Some("oi")), "oi");
        assert_eq!(preview_text("image", None), "Foto");
        assert_eq!(preview_text("image", Some("legenda")), "Foto: legenda");
        assert_eq!(preview_text("ptt", None), "Mensagem de voz");
    }

    #[test]
    fn formata_telefones_e_nao_vaza_lid() {
        assert_eq!(format_phone_number("5511987654321"), "+55 11 98765-4321");
        assert_eq!(format_phone_number("551134567890"), "+55 11 3456-7890");
        assert_eq!(format_phone_number("14155550199"), "+14155550199");

        let store = Store::open_memory().expect("store");
        store
            .save_lid_mapping("5511987654321", "196439036698763")
            .expect("save lid");

        assert_eq!(
            resolve_phone_display(&store, "196439036698763@lid"),
            "+55 11 98765-4321"
        );
        assert_eq!(resolve_phone_display(&store, "42619665182730@lid"), "");
        assert_eq!(
            resolve_phone_display(&store, "5511987654321@s.whatsapp.net"),
            "+55 11 98765-4321"
        );
        assert_eq!(
            resolve_phone_display(&store, "120363000000@g.us"),
            "Grupo do WhatsApp"
        );
    }

    #[test]
    fn expira_status_apos_24_horas() {
        let now = 1_800_000_000i64;
        assert!(is_story_active(now - 60, "text", now));
        assert!(is_story_active(now - (STORY_TTL_SECS - 1), "image", now));
        assert!(!is_story_active(now - STORY_TTL_SECS, "text", now));
        assert!(!is_story_active(now - STORY_TTL_SECS - 3600, "image", now));
        assert!(!is_story_active(now - 60, "revoked", now));
        assert!(!is_story_active(now - 60, "hidden", now));
        assert!(!is_story_active(0, "text", now));
    }
}
