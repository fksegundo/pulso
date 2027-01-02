#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
//! Pulso — cliente `WhatsApp` & Telegram desktop nativo em Rust + Slint.

mod ai;
mod media_io;
mod notifications;
mod scheduler;
mod settings;
mod sticker_anim;
mod transcribe;
mod tray;
mod updater;
mod video_player;

use std::path::PathBuf;
use std::sync::mpsc as std_mpsc;
use std::sync::Arc;

use i_slint_backend_winit::winit::window::ResizeDirection;
use i_slint_backend_winit::WinitWindowAccessor;
use rz_client::{send_read_receipt, Client, Event};
use rz_hub::{AccountBackend, AccountHub};
use rz_store::Store;
use settings::AppSettings;
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};

// código gerado pelo slint — fora do nosso controle e reescrito a cada
// build; lints de estilo/corretude se aplicam a código escrito à mão
#[allow(clippy::all, clippy::pedantic, clippy::nursery, clippy::restriction)]
mod slint_gen {
    use slint::include_modules;
    include_modules!();
}
use slint_gen::*;

#[derive(Clone)]
struct UiChat {
    jid: String,
    account: String,
    platform: String,
    account_label: String,
    name: String,
    preview: String,
    ts: i64,
    unread: i32,
    pinned: bool,
    muted: bool,
    last_from_me: bool,
    last_status: String,
}

/// Evento envelopado com a conta de origem — o loop da UI nunca mistura
/// conversas de contas diferentes mesmo quando o jid coincide.
enum UiEvent {
    Wa(String, Event),
    Tg(String, rz_telegram::TgEvent),
}

/// Acesso multi-conta sobre o hub: resolve backend, cliente whatsapp e
/// store da conta certa no momento do uso — contas adicionadas em runtime
/// ficam utilizáveis sem rewiring dos callbacks.
struct Accounts {
    hub: Arc<AccountHub>,
}

impl Accounts {
    fn entries(&self) -> Vec<rz_hub::AccountEntry> {
        self.hub.accounts()
    }

    fn backend(&self, id_or_label: &str) -> Option<AccountBackend> {
        self.hub.backend(Some(id_or_label)).ok()
    }

    /// Cliente whatsapp da conta — recursos exclusivos do WA degradam
    /// para None em contas telegram (stories, presença granulada etc.)
    fn wa(&self, id_or_label: &str) -> Option<Client> {
        self.backend(id_or_label)
            .and_then(|b| b.as_whatsapp().cloned())
    }

    fn store(&self, id_or_label: &str) -> Option<Arc<Store>> {
        self.hub.store_of(id_or_label).ok()
    }

    fn default_id(&self) -> Option<String> {
        self.hub.default_account().map(|e| e.id)
    }

    fn entry(&self, id_or_label: &str) -> Option<rz_hub::AccountEntry> {
        self.entries()
            .into_iter()
            .find(|e| e.id == id_or_label || e.label == id_or_label)
    }

    fn media_dir(&self, id_or_label: &str) -> Option<PathBuf> {
        self.entry(id_or_label).map(|e| e.media_dir)
    }

    /// Resolve a conta de uma conversa: para envio manual o alvo é a aba
    /// ativa se houver conta específica, senão a conta padrão.
    fn compose_account(&self, active_account: &str) -> Option<String> {
        if !active_account.is_empty() {
            return Some(active_account.to_string());
        }
        self.default_id()
    }
}

/// Garante ícone e entrada `.desktop` em `~/.local/share` para que o Wayland/KDE
/// exiba o ícone do Pulso na barra de tarefas e associe cliques em notificações.
fn ensure_desktop_integration() {
    #[cfg(target_os = "linux")]
    {
        let data_home = std::env::var("XDG_DATA_HOME").map_or_else(
            |_| {
                let home = std::env::var("HOME")
                    .unwrap_or_else(|_| std::env::temp_dir().to_string_lossy().into_owned());
                PathBuf::from(home).join(".local/share")
            },
            PathBuf::from,
        );
        let icon_dir = data_home.join("icons/hicolor/scalable/apps");
        let app_dir = data_home.join("applications");
        let _ = std::fs::create_dir_all(&icon_dir);
        let _ = std::fs::create_dir_all(&app_dir);

        let icon_path = icon_dir.join("pulso.svg");
        let _ = std::fs::write(&icon_path, include_bytes!("../assets/pulso-icon.svg"));

        let exe = std::env::current_exe()
            .map_or_else(|_| "rz-app".into(), |p| p.to_string_lossy().into_owned());
        let desktop = format!(
            "[Desktop Entry]\n\
             Type=Application\n\
             Name=Pulso\n\
             Comment=Cliente WhatsApp e Telegram desktop nativo\n\
             Exec={exe}\n\
             Icon={}\n\
             Terminal=false\n\
             Categories=Network;InstantMessaging;\n\
             StartupWMClass=pulso\n",
            icon_path.to_string_lossy()
        );
        let _ = std::fs::write(app_dir.join("pulso.desktop"), desktop);
    }
}

fn db_path() -> PathBuf {
    let p = rz_control::default_db_path();
    if let Some(parent) = p.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    p
}

fn models_dir() -> PathBuf {
    let p = db_path();
    let dir = p
        .parent()
        .unwrap_or_else(|| std::path::Path::new("."))
        .join("models");
    let _ = std::fs::create_dir_all(&dir);
    dir
}

fn now_ts() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

#[derive(Clone, Copy)]
struct LocalTm {
    tm_year: i32,
    tm_mon: i32,
    tm_mday: i32,
    tm_yday: i32,
    tm_hour: i32,
    tm_min: i32,
}

#[cfg(unix)]
#[allow(unsafe_code)]
fn local_tm(ts: i64) -> LocalTm {
    let t = ts as libc::time_t;
    // SAFETY: libc::tm é POD e será totalmente preenchido por localtime_r.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    // SAFETY: ponteiros válidos e thread-safe (localtime_r).
    unsafe { libc::localtime_r(&raw const t, &raw mut tm) };
    LocalTm {
        tm_year: tm.tm_year,
        tm_mon: tm.tm_mon,
        tm_mday: tm.tm_mday,
        tm_yday: tm.tm_yday,
        tm_hour: tm.tm_hour,
        tm_min: tm.tm_min,
    }
}

#[cfg(windows)]
#[allow(unsafe_code)]
fn local_tm(ts: i64) -> LocalTm {
    use windows_sys::Win32::Foundation::{FILETIME, SYSTEMTIME};
    use windows_sys::Win32::System::Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime};

    // Windows FILETIME: intervalos de 100ns desde 1601-01-01 (11644473600s antes de 1970-01-01)
    let ticks = (ts.saturating_add(11_644_473_600)).max(0) as u64 * 10_000_000;
    let utc = FILETIME {
        dwLowDateTime: (ticks & 0xFFFF_FFFF) as u32,
        dwHighDateTime: (ticks >> 32) as u32,
    };
    let mut utc_st: SYSTEMTIME = unsafe { std::mem::zeroed() };
    let mut st: SYSTEMTIME = unsafe { std::mem::zeroed() };
    unsafe {
        FileTimeToSystemTime(&raw const utc, &raw mut utc_st);
        SystemTimeToTzSpecificLocalTime(std::ptr::null(), &raw const utc_st, &raw mut st);
    }
    let year = i32::from(st.wYear);
    let mon = i32::from(st.wMonth).saturating_sub(1);
    let mday = i32::from(st.wDay);
    LocalTm {
        tm_year: year - 1900,
        tm_mon: mon,
        tm_mday: mday,
        tm_yday: mon * 31 + mday,
        tm_hour: i32::from(st.wHour),
        tm_min: i32::from(st.wMinute),
    }
}

#[cfg(not(any(unix, windows)))]
fn local_tm(ts: i64) -> LocalTm {
    let days = ts.div_euclid(86_400);
    let secs = ts.rem_euclid(86_400);
    LocalTm {
        tm_year: 70 + (days / 365) as i32,
        tm_mon: ((days % 365) / 30) as i32,
        tm_mday: ((days % 30) + 1) as i32,
        tm_yday: (days % 365) as i32,
        tm_hour: (secs / 3600) as i32,
        tm_min: ((secs % 3600) / 60) as i32,
    }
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
        .map_or_else(|| "#".into(), |c| c.to_uppercase().collect())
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
            .filter(char::is_ascii_digit)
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
    SEARCH_FILTER
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

fn ui_chat_filter() -> i32 {
    *CHAT_FILTER
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

static CHAT_PAGE_LIMIT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(80);
static MSG_PAGE_LIMIT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(80);

/// Conversas de uma conta, já com a identidade visual embutida.
/// `needle`/`chat_filter` seguem a mesma lógica da era mono-conta.
/// Suporta infinite-scroll (cresce sob demanda com `CHAT_PAGE_LIMIT`), mantendo
/// a busca sobre todo o banco local.
fn load_chats_one(
    store: &Store,
    account: &str,
    platform: &str,
    account_label: &str,
    filter: &str,
    chat_filter: i32,
    out: &mut Vec<UiChat>,
) -> (i32, bool) {
    const MAX_SEARCH_CHATS: usize = 120;

    let mut total_unread = 0i32;
    let mut has_more = false;
    let needle = filter.trim().to_lowercase();
    let max_items = if chat_filter == 1 {
        usize::MAX
    } else if needle.is_empty() {
        CHAT_PAGE_LIMIT
            .load(std::sync::atomic::Ordering::Relaxed)
            .max(80)
    } else {
        MAX_SEARCH_CHATS
    };
    let now = now_ts();
    if let Ok(chats) = store.chats_with_meta() {
        let mut candidates: Vec<rz_store::ChatMetaRow> = Vec::new();
        for c in chats {
            if c.jid == "status@broadcast" {
                continue;
            }
            if needle.is_empty() && chat_filter != 1 && c.last_ts == 0 && !c.pinned {
                continue;
            }
            if c.unread > 0 {
                total_unread = total_unread.saturating_add(c.unread as i32);
            }
            if chat_filter == 1 && c.unread == 0 {
                continue;
            }
            let is_tg_megagroup = c.jid.starts_with("tg:channel:")
                && store
                    .kv_get(&format!("tg:is_group:{}", c.jid))
                    .ok()
                    .flatten()
                    .is_some_and(|v| v == b"1");
            let is_group =
                c.jid.ends_with("@g.us") || c.jid.starts_with("tg:chat:") || is_tg_megagroup;
            let is_channel = c.jid.ends_with("@newsletter")
                || (c.jid.starts_with("tg:channel:") && !is_tg_megagroup);
            if chat_filter == 2 && !is_group {
                continue;
            }
            if chat_filter == 3 && !is_channel {
                continue;
            }
            candidates.push(c);
        }
        // fixadas sempre no topo, depois por recência
        candidates.sort_by_key(|c| (!c.pinned, std::cmp::Reverse(c.last_ts)));
        let mut added = 0usize;
        for c in candidates {
            let rz_store::ChatMetaRow {
                jid,
                name,
                last_ts,
                unread,
                pinned,
                mute_until,
            } = c;
            if added >= max_items {
                has_more = true;
                break;
            }
            let display = name
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| chat_display_name(store, &jid));
            if !needle.is_empty() {
                let hay_name = display.to_lowercase();
                let hay_num = jid.split('@').next().unwrap_or(&jid).to_lowercase();
                let hay_phone = resolve_phone_display(store, &jid).to_lowercase();
                let hay_phone_digits: String =
                    hay_phone.chars().filter(char::is_ascii_digit).collect();
                if !hay_name.contains(&needle)
                    && !hay_num.contains(&needle)
                    && !hay_phone.contains(&needle)
                    && !hay_phone_digits.contains(&needle)
                {
                    continue;
                }
            }
            let (preview, last_from_me, last_status) =
                match store.last_message_preview(&jid).ok().flatten() {
                    Some((kind, body, from_me, status)) => {
                        (preview_text(&kind, body.as_deref()), from_me, status)
                    }
                    None => (String::new(), false, String::new()),
                };
            let clean_preview: String = preview
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .chars()
                .take(60)
                .collect();
            out.push(UiChat {
                jid,
                account: account.to_string(),
                platform: platform.to_string(),
                account_label: account_label.to_string(),
                name: display,
                preview: clean_preview,
                ts: last_ts,
                unread: unread as i32,
                pinned,
                muted: mute_until > now,
                last_from_me,
                last_status,
            });
            added += 1;
        }
    }
    (total_unread, has_more)
}

/// Lista multi-conta: agrega todas as contas (visão "Todas") ou só a conta
/// da aba ativa, mantendo a ordenação global por recência e paginação sob demanda.
fn load_chats(
    accounts: &Accounts,
    active_account: &str,
    filter: &str,
    chat_filter: i32,
) -> (Vec<UiChat>, i32, bool) {
    let page_limit = CHAT_PAGE_LIMIT
        .load(std::sync::atomic::Ordering::Relaxed)
        .max(80);
    let mut out = Vec::new();
    let mut total_unread = 0i32;
    let mut has_more = false;
    for entry in accounts.entries() {
        let Some(store) = accounts.store(&entry.id) else {
            continue;
        };
        if !active_account.is_empty() && entry.id != active_account {
            // soma não lidas globais mesmo quando outra aba está ativa, para
            // que o badge "Todas" nunca fique menor que a soma das contas
            if let Ok(chats) = store.chats() {
                for (jid, _, _last_ts, unread) in chats {
                    if jid != "status@broadcast" && unread > 0 {
                        total_unread = total_unread.saturating_add(unread as i32);
                    }
                }
            }
            continue;
        }
        let platform = match entry.platform {
            rz_hub::Platform::WhatsApp => "whatsapp",
            rz_hub::Platform::Telegram => "telegram",
        };
        let (acc_unread, acc_more) = load_chats_one(
            &store,
            &entry.id,
            platform,
            &entry.label,
            filter,
            chat_filter,
            &mut out,
        );
        total_unread += acc_unread;
        has_more |= acc_more;
    }
    out.sort_by_key(|c| (!c.pinned, std::cmp::Reverse(c.ts)));
    if chat_filter != 1 && out.len() > page_limit {
        out.truncate(page_limit);
        has_more = true;
    }
    (out, total_unread, has_more)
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

/// Subtítulo "via `WhatsApp` · Apelido" do cabeçalho da conversa.
fn via_label(accounts: &Accounts, account: &str) -> String {
    accounts
        .entry(account)
        .map(|e| {
            let plat = if e.platform == rz_hub::Platform::Telegram {
                "Telegram"
            } else {
                "WhatsApp"
            };
            format!("via {plat} · {}", e.label)
        })
        .unwrap_or_default()
}

/// Conta whatsapp principal da UI para recursos WA-centricos (stories,
/// perfil próprio): a da conversa aberta se for WA, senão a primeira WA.
fn default_wa(accounts: &Accounts) -> Option<(Client, Arc<Store>)> {
    let wa_entry = |e: &rz_hub::AccountEntry| e.platform == rz_hub::Platform::WhatsApp;
    let entries = accounts.entries();
    let pick = entries
        .iter()
        .find(|e| wa_entry(e) && Some(&e.id) == accounts.default_id().as_ref())
        .or_else(|| entries.iter().find(|e| wa_entry(e)))?;
    let client = accounts.wa(&pick.id)?;
    let store = accounts.store(&pick.id)?;
    Some((client, store))
}

/// Estado do modal "+ Nova Conta": qual conta está sendo autenticada e em
/// que plataforma — os eventos de QR/auth são roteados para cá em vez da
/// tela cheia de pareamento quando o modal está aberto para ela.
type PendingAdd = Arc<std::sync::Mutex<Option<(String, String)>>>;

/// Resultado pendente de busca de GIFs aguardando o timer da UI.
type PendingGifs = Arc<std::sync::Mutex<Option<Result<Vec<media_io::GifResult>, String>>>>;

/// QR novo chegou: se o modal de nova conta está aberto para esta conta o
/// código vai para lá; senão cai na tela cheia de pareamento (primeiro uso).
/// Com o onboarding aberto a tela cheia nunca rouba o foco — o usuário pode
/// estar voltando da tela de pareamento para trocar de plataforma.
fn route_qr_to_ui(
    app: &AppWindow,
    account: &str,
    payload: &str,
    pending: &PendingAdd,
    accounts: &Accounts,
) {
    let in_modal = pending
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_ref()
        .is_some_and(|(id, _)| id == account);
    if in_modal {
        if let Some(img) = qr_image(payload) {
            app.set_add_qr_image(img);
            app.set_add_has_qr(true);
        }
        app.set_add_state(SharedString::from("qr"));
    } else {
        // tela cheia só para a conta padrão WhatsApp e nunca com onboarding aberto —
        // QR de conta secundária, Telegram ou vestigial não rouba a tela
        let is_default_wa = accounts.default_id().as_deref() == Some(account)
            && accounts
                .entry(account)
                .is_some_and(|e| e.platform == rz_hub::Platform::WhatsApp);
        if is_default_wa && !app.get_onboarding_open() {
            if let Some(img) = qr_image(payload) {
                app.set_qr_image(img);
                app.set_has_qr(true);
                app.set_needs_pairing(true);
            }
        }
    }
}

/// Login concluído: fecha o modal se era dessa conta e repovoa as abas.
fn finish_add_modal(app: &AppWindow, account: &str, pending: &PendingAdd) {
    let was_pending = {
        let mut slot = pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if slot.as_ref().is_some_and(|(id, _)| id == account) {
            *slot = None;
            true
        } else {
            false
        }
    };
    if was_pending {
        app.set_add_account_open(false);
        app.set_add_state(SharedString::from("pick"));
        app.set_add_status(SharedString::from(""));
        app.set_add_has_qr(false);
    }
}

/// Registra a conta no hub, marca como pendente de auth no modal e dispara
/// a conexão em background — compartilhado entre o modal "+ Nova Conta" e o
/// onboarding de primeiro uso, que passam pelo mesmo fluxo de login guiado.
fn start_account_auth(
    platform_str: &str,
    accounts: &Accounts,
    bridged: &Arc<std::sync::Mutex<std::collections::HashSet<String>>>,
    ev_tx: &std_mpsc::Sender<UiEvent>,
    pending: &PendingAdd,
    weak: &slint::Weak<AppWindow>,
    rt: &tokio::runtime::Handle,
) -> Option<String> {
    let hub = &accounts.hub;
    let parsed = match platform_str {
        "telegram" => rz_hub::Platform::Telegram,
        _ => rz_hub::Platform::WhatsApp,
    };
    // rótulo automático numerado — o usuário renomeia depois nas configurações
    let count = accounts
        .entries()
        .iter()
        .filter(|e| e.platform == parsed)
        .count();
    let label = match parsed {
        rz_hub::Platform::Telegram => format!("Telegram {}", count + 1),
        rz_hub::Platform::WhatsApp => format!("WhatsApp {}", count + 1),
    };
    let tg_creds = if parsed == rz_hub::Platform::Telegram {
        let id = std::env::var("PULSO_TG_API_ID")
            .ok()
            .and_then(|v| v.parse::<i32>().ok());
        let hash = std::env::var("PULSO_TG_API_HASH").ok();
        if id.is_none() || hash.is_none() {
            if let Some(app) = weak.upgrade() {
                app.set_add_status(SharedString::from(
                    "Configure PULSO_TG_API_ID e PULSO_TG_API_HASH no ambiente (my.telegram.org)",
                ));
            }
            return None;
        }
        (id, hash)
    } else {
        (None, None)
    };
    let entry = match hub.add_account(parsed, &label, tg_creds.0, tg_creds.1) {
        Ok(e) => e,
        Err(e) => {
            if let Some(app) = weak.upgrade() {
                app.set_add_status(SharedString::from(format!("erro ao criar conta: {e}")));
            }
            return None;
        }
    };
    *pending
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) =
        Some((entry.id.clone(), platform_str.to_string()));
    if let Some(app) = weak.upgrade() {
        app.set_add_platform(SharedString::from(platform_str));
        app.set_add_status(SharedString::from(""));
        app.set_add_has_qr(false);
        // whatsapp vai direto para o QR; telegram escolhe telefone/bot/QR
        app.set_add_state(SharedString::from(
            if parsed == rz_hub::Platform::Telegram {
                "tg-phone"
            } else {
                "qr"
            },
        ));
    }
    // instancia o backend e liga a ponte de eventos ANTES de disparar o
    // connect assíncrono: evita corrida de flock e garante que o primeiro
    // Event::QrCode(ref0) não se perca antes do timer de 400ms
    let sync_history = weak.upgrade().is_none_or(|a| a.get_add_sync_history());
    if let Ok(rz_hub::AccountBackend::WhatsApp(wa)) = hub.backend(Some(&entry.id)) {
        wa.set_require_full_sync(sync_history);
    }
    spawn_account_bridges(hub, bridged, ev_tx);
    let hub2 = Arc::clone(hub);
    let id = entry.id.clone();
    rt.spawn(async move {
        if let Err(e) = hub2.connect_account(Some(&id)).await {
            tracing::warn!("conectar conta nova {id}: {e}");
        }
    });
    Some(entry.id)
}

/// Notificação de mensagem telegram — mesmo espírito da whatsapp, mas o
/// corpo vem do texto plano do evento e o título leva o prefixo da conta.
fn notify_tg(
    msg: &rz_telegram::TgMessageEvent,
    store: &Store,
    account: &str,
    accounts: &Accounts,
    show_preview: bool,
    click_tx: &std_mpsc::Sender<notifications::NotificationTarget>,
) {
    if store.chat_is_muted(&msg.chat, now_ts()) {
        return;
    }
    let label = accounts
        .entry(account)
        .map_or_else(|| account.to_string(), |e| e.label);
    let chat_name = chat_display_name(store, &msg.chat);
    let body = if show_preview {
        msg.text.clone().unwrap_or_else(|| {
            if msg.has_media {
                "mídia".into()
            } else {
                String::new()
            }
        })
    } else {
        "Nova mensagem".into()
    };
    notifications::show_message_notification(
        &format!("[TG · {label}] {chat_name}"),
        &body,
        notifications::NotificationTarget {
            account: account.to_string(),
            chat_jid: msg.chat.clone(),
            msg_id: msg.msg_id.to_string(),
        },
        click_tx.clone(),
    );
}

/// Abre uma ponte de eventos para cada conta ainda sem ponte: whatsapp e
/// telegram alimentam o mesmo canal com envelopes distintos, preservando o
/// detalhe nativo de cada plataforma (a UI whatsapp consome presença,
/// recibos e progresso de sync que o evento unificado não carrega).
fn spawn_account_bridges(
    hub: &Arc<AccountHub>,
    bridged: &Arc<std::sync::Mutex<std::collections::HashSet<String>>>,
    ev_tx: &std_mpsc::Sender<UiEvent>,
) {
    for entry in hub.accounts() {
        {
            let set = bridged
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if set.contains(&entry.id) {
                continue; // já tem ponte
            }
        }
        let Ok(backend) = hub.backend(Some(&entry.id)) else {
            continue; // sem credenciais ainda — retentativa no próximo scan
        };
        bridged
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(entry.id.clone());
        match backend.platform() {
            rz_hub::Platform::WhatsApp => {
                let Some(mut rx) = backend.wa_events() else {
                    continue;
                };
                let id = entry.id;
                let tx = ev_tx.clone();
                std::thread::spawn(move || {
                    let rt2 = match tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                    {
                        Ok(rt) => rt,
                        Err(e) => {
                            tracing::warn!("ponte {id}: falha ao criar runtime: {e}");
                            return;
                        }
                    };
                    rt2.block_on(async move {
                        loop {
                            match rx.recv().await {
                                Ok(ev) => {
                                    if tx.send(UiEvent::Wa(id.clone(), ev)).is_err() {
                                        break;
                                    }
                                }
                                Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                                    tracing::warn!("ponte {id}: {n} eventos perdidos (lagged)");
                                }
                                Err(_) => break,
                            }
                        }
                    });
                });
            }
            rz_hub::Platform::Telegram => {
                let Some(mut rx) = backend.tg_events() else {
                    continue;
                };
                let id = entry.id;
                let tx = ev_tx.clone();
                std::thread::spawn(move || {
                    let rt2 = match tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                    {
                        Ok(rt) => rt,
                        Err(e) => {
                            tracing::warn!("ponte {id}: falha ao criar runtime: {e}");
                            return;
                        }
                    };
                    rt2.block_on(async move {
                        loop {
                            match rx.recv().await {
                                Ok(ev) => {
                                    if tx.send(UiEvent::Tg(id.clone(), ev)).is_err() {
                                        break;
                                    }
                                }
                                Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                                    tracing::warn!("ponte {id}: {n} eventos perdidos (lagged)");
                                }
                                Err(_) => break,
                            }
                        }
                    });
                });
            }
        }
    }
}

/// Carrega variáveis de ambiente de arquivos `.env` conhecidos (diretório de
/// dados do Pulso e diretório de trabalho) sem sobrescrever variáveis já
/// definidas no ambiente. Mapeia também os nomes usuais de credenciais do
/// Telegram (`TELEGRAM_APP_ID` / `TELEGRAM_API_ID` e
/// `TELEGRAM_APP_API_HASH` / `TELEGRAM_API_HASH`) para `PULSO_TG_API_ID` e
/// `PULSO_TG_API_HASH`.
fn load_dotenv_if_present() {
    let mut candidates = Vec::new();
    if let Some(dir) = db_path().parent() {
        candidates.push(dir.join(".env"));
    }
    candidates.push(PathBuf::from(".env"));

    let mut pairs: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    for file in candidates {
        let Ok(content) = std::fs::read_to_string(&file) else {
            continue;
        };
        for raw_line in content.lines() {
            let line = raw_line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let line = line.strip_prefix("export ").unwrap_or(line);
            let Some((k, v)) = line.split_once('=') else {
                continue;
            };
            let key = k.trim();
            if key.is_empty() {
                continue;
            }
            let mut val = v.trim().to_string();
            if (val.starts_with('"') && val.ends_with('"') && val.len() >= 2)
                || (val.starts_with('\'') && val.ends_with('\'') && val.len() >= 2)
            {
                val = val[1..val.len() - 1].to_string();
            }
            if !val.is_empty() {
                pairs.entry(key.to_string()).or_insert(val);
            }
        }
    }

    for (k, v) in &pairs {
        if std::env::var(k).is_err() {
            std::env::set_var(k, v);
        }
    }

    if std::env::var("PULSO_TG_API_ID").is_err() {
        if let Some(v) = pairs
            .get("PULSO_TG_API_ID")
            .or_else(|| pairs.get("TELEGRAM_APP_ID"))
            .or_else(|| pairs.get("TELEGRAM_API_ID"))
            .cloned()
            .or_else(|| std::env::var("TELEGRAM_APP_ID").ok())
            .or_else(|| std::env::var("TELEGRAM_API_ID").ok())
        {
            if !v.trim().is_empty() {
                std::env::set_var("PULSO_TG_API_ID", v.trim());
            }
        }
    }
    if std::env::var("PULSO_TG_API_HASH").is_err() {
        if let Some(v) = pairs
            .get("PULSO_TG_API_HASH")
            .or_else(|| pairs.get("TELEGRAM_APP_API_HASH"))
            .or_else(|| pairs.get("TELEGRAM_API_HASH"))
            .cloned()
            .or_else(|| std::env::var("TELEGRAM_APP_API_HASH").ok())
            .or_else(|| std::env::var("TELEGRAM_API_HASH").ok())
        {
            if !v.trim().is_empty() {
                std::env::set_var("PULSO_TG_API_HASH", v.trim());
            }
        }
    }
}

fn main() -> anyhow::Result<()> {
    load_dotenv_if_present();
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info,rz_client=info".into()),
        )
        .init();

    let path = std::env::args().nth(1).map_or_else(db_path, PathBuf::from);
    // o hub é o dono das contas: migra o banco legado in-place (sem copiar
    // `.db` separado do `-wal`) e instancia o backend com flock exclusivo.
    // Duas instâncias no mesmo banco corrompem o ratchet das sessões signal
    // — o flock sobrevive a kill -9 porque o kernel solta a trava na morte.
    let accounts_dir = path
        .parent()
        .map_or_else(|| PathBuf::from("accounts"), |d| d.join("accounts"));
    let hub = match rz_hub::AccountHub::open(&accounts_dir, Some(&path)) {
        Ok(h) => std::sync::Arc::new(h),
        Err(e) => return Err(anyhow::anyhow!("abrir registro de contas: {e}")),
    };
    // primeiro uso: nenhuma conta registrada — a infra do app inteira depende
    // de uma conta padrão existir (store de configurações, media dir), então
    // uma whatsapp vestigial é criada só para sustentar o arranque. ela NÃO
    // conecta: o onboarding pergunta idioma e plataforma primeiro — se a
    // escolha for whatsapp ela mesma vira a conta real; se for telegram é
    // removida do registro (os arquivos ficam, como em qualquer remoção)
    let first_run = hub.accounts().is_empty();
    let mut vestige_id: Option<String> = None;
    if first_run {
        match hub.add_account(rz_hub::Platform::WhatsApp, "principal", None, None) {
            Ok(e) => vestige_id = Some(e.id),
            Err(e) => return Err(anyhow::anyhow!("criar conta inicial: {e}")),
        }
    }
    let backend = match hub.backend(None) {
        Ok(b) => b,
        Err(rz_hub::HubError::Store(rz_store::StoreError::Locked(lock_path))) => {
            eprintln!(
                "Pulso já está rodando com este banco ({}).\n\
                 Feche a outra instância primeiro — duas instâncias corrompem a sessão.",
                lock_path.display()
            );
            std::process::exit(1);
        }
        Err(e) => return Err(anyhow::anyhow!("instanciar conta padrão: {e}")),
    };
    // configurações e staging seguem o store da conta padrão qualquer que
    // seja a plataforma; recursos exclusivos de whatsapp resolvem a conta
    // wa disponível na hora de usar (default_wa) — degradam sem ela
    let store = std::sync::Arc::clone(backend.store());
    let default_entry = hub.default_account();
    let media_dir = default_entry
        .as_ref()
        .map_or_else(|| PathBuf::from("media"), |e| e.media_dir.clone());
    let client_opt = backend.as_whatsapp().cloned();
    let settings = Arc::new(std::sync::Mutex::new(AppSettings::load(&store)));
    if let Some(client) = &client_opt {
        client.set_auto_download_media(
            settings
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .auto_download_media,
        );
    }

    let accounts = Arc::new(Accounts {
        hub: Arc::clone(&hub),
    });

    // runtime tokio em thread separada — a thread principal é do Slint
    let rt = tokio::runtime::Runtime::new()?;
    let rt_handle = rt.handle().clone();
    {
        let hub_conn = Arc::clone(&hub);
        std::thread::spawn(move || {
            rt.block_on(async move {
                // no primeiro uso a conexão espera o onboarding — parear antes
                // de o usuário escolher a plataforma era exatamente o problema
                if !first_run {
                    let h = hub_conn.clone();
                    tokio::spawn(async move {
                        h.connect_all().await;
                    });
                }
                // mantém o runtime vivo para sempre
                std::future::pending::<()>().await;
            });
        });
    }

    // fan-in de eventos: uma ponte por conta, envelope com o id da conta.
    // contas criadas em runtime ganham ponte pelo timer de rescan — inclusive
    // as adicionadas pelo pulso-cli no socket de controle
    let (ev_tx, ev_rx) = std_mpsc::channel::<UiEvent>();
    let bridged: Arc<std::sync::Mutex<std::collections::HashSet<String>>> =
        Arc::new(std::sync::Mutex::new(std::collections::HashSet::new()));
    spawn_account_bridges(&hub, &bridged, &ev_tx);

    ensure_desktop_integration();
    let _ = slint::set_xdg_app_id("pulso");
    let app = AppWindow::new()?;
    let weak = app.as_weak();

    // aplica configurações persistidas na UI
    {
        let cfg = settings
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        app.set_cfg_notifications_enabled(cfg.notifications_enabled);
        app.set_cfg_notifications_preview(cfg.notifications_preview);
        app.set_cfg_notify_status(cfg.notify_status);
        app.set_cfg_show_delivery_status(cfg.show_delivery_status);
        app.set_cfg_send_read_receipts(cfg.send_read_receipts);
        app.set_cfg_send_typing_indicator(cfg.send_typing_indicator);
        app.set_cfg_enter_to_send(cfg.enter_to_send);
        app.set_cfg_font_size_level(cfg.font_size_level);
        app.set_cfg_compact_chat_list(cfg.compact_chat_list);
        app.set_cfg_reopen_last_chat(cfg.reopen_last_chat);
        app.set_cfg_minimize_to_tray(cfg.minimize_to_tray);
        app.set_cfg_language(cfg.language);
        app.set_cfg_stt_mode(cfg.stt_mode);
        app.set_cfg_stt_api_url(SharedString::from(cfg.stt_api_url.as_str()));
        app.set_cfg_stt_api_key(SharedString::from(cfg.stt_api_key.as_str()));
        app.set_cfg_stt_api_model(SharedString::from(cfg.stt_api_model.as_str()));
        app.set_cfg_stt_language(SharedString::from(cfg.stt_language.as_str()));
        app.set_cfg_stt_hybrid_order(SharedString::from(cfg.stt_hybrid_order.as_str()));
        app.set_cfg_ai_default_provider(SharedString::from(cfg.ai_default_provider.as_str()));
        app.set_cfg_ai_default_model(SharedString::from(cfg.ai_default_model.as_str()));
        app.set_cfg_ai_image_model(SharedString::from(cfg.ai_image_model.as_str()));
        app.set_cfg_ai_openrouter_key(SharedString::from(cfg.ai_openrouter_key.as_str()));
        app.set_cfg_ai_gemini_key(SharedString::from(cfg.ai_gemini_key.as_str()));
        app.set_cfg_ai_openai_key(SharedString::from(cfg.ai_openai_key.as_str()));
        app.set_cfg_ai_groq_key(SharedString::from(cfg.ai_groq_key.as_str()));
        app.set_cfg_ai_custom_url(SharedString::from(cfg.ai_custom_url.as_str()));
        app.set_cfg_ai_custom_key(SharedString::from(cfg.ai_custom_key.as_str()));
        app.set_ai_image_available(cfg.ai_config().has_image_capable_provider());
        app.global::<I18n>().set_lang(cfg.language);
    }
    let ai_session: Arc<std::sync::Mutex<AiPanelSession>> =
        Arc::new(std::sync::Mutex::new(AiPanelSession::default()));
    let (ai_ui_tx, ai_ui_rx) = std_mpsc::channel::<AiUiEvent>();
    // canal de cliques em notificações desktop (KDE Plasma / Linux)
    let (notif_click_tx, notif_click_rx) = std_mpsc::channel::<notifications::NotificationTarget>();
    // primeiro uso abre no onboarding (idioma → plataforma) em vez de cair
    // direto no pareamento whatsapp em português
    app.set_onboarding_open(first_run);
    let (tray_tx, tray_rx) = std::sync::mpsc::channel::<tray::TrayCommand>();
    let tray_handle = tray::spawn(
        tray_tx,
        settings
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .language,
    );
    app.set_app_version(SharedString::from(updater::CURRENT_VERSION));
    apply_quick_reactions(&app, &load_quick_reactions(&store));
    if let Some(client) = &client_opt {
        load_my_profile(&app, client, &store);
    }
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
        let to_tray = cfg_close
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .minimize_to_tray
            && tray_close.is_active();
        if to_tray {
            WINDOW_HIDDEN.store(true, std::sync::atomic::Ordering::Relaxed);
            if let Some(app) = weak_close.upgrade() {
                app.invoke_story_video_stop();
                let _ = app.hide();
                return;
            }
        }
        let _ = slint::quit_event_loop();
    });
    let cfg_close_req = Arc::clone(&settings);
    let tray_close_req = tray_handle.clone();
    let weak_close_req = weak.clone();
    app.window().on_close_requested(move || {
        let to_tray = cfg_close_req
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .minimize_to_tray
            && tray_close_req.is_active();
        if to_tray {
            WINDOW_HIDDEN.store(true, std::sync::atomic::Ordering::Relaxed);
            if let Some(app) = weak_close_req.upgrade() {
                app.invoke_story_video_stop();
            }
        } else {
            let _ = slint::quit_event_loop();
        }
        slint::CloseRequestResponse::HideWindow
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
    // conversa ativa: (conta, jid) — a chave composta é o que permite
    // a mesma pessoa aberta em duas contas sem ambiguidade de roteamento
    let current_chat = Arc::new(std::sync::Mutex::new((String::new(), String::new())));
    // conta sendo autenticada no modal "+ Nova Conta": (id, plataforma)
    let pending_add: PendingAdd = Arc::new(std::sync::Mutex::new(None));

    // avisos internos para a UI (falhas de envio etc.) — consumidos pelo timer
    let (notice_tx, notice_rx) = std::sync::mpsc::channel::<String>();

    // worker de envio dedicado: recebe (conta, jid, texto, resposta-a?) — a
    // abstração de backend faz texto e reply funcionarem igual nas duas plataformas
    let (send_tx, mut send_rx) =
        tokio::sync::mpsc::channel::<(String, String, String, Option<(String, String)>)>(32);
    let acc_send = Arc::clone(&accounts);
    let notice_send = notice_tx.clone();
    rt_handle.spawn(async move {
        while let Some((account, jid, text, reply)) = send_rx.recv().await {
            let Some(backend) = acc_send.backend(&account) else {
                let _ = notice_send.send(format!("conta desconhecida: {account}"));
                continue;
            };
            let fut = match &reply {
                Some((qid, _qsender)) => backend.send_reply(&jid, &text, qid).await,
                None => backend.send_text(&jid, &text).await,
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
    let _store_cb = Arc::clone(&store);
    let rt_sel = Arc::clone(&reply_target);
    let et_sel = Arc::clone(&edit_target);
    let fs_sel = Arc::clone(&forward_selected);
    let cc = Arc::clone(&current_chat);
    let weak2 = weak.clone();
    let acc_sel = Arc::clone(&accounts);
    let rt_read = rt_handle.clone();
    let gm_sel = Arc::clone(&group_members_cache);
    let notice_sel = notice_tx.clone();
    let md_sel = media_dir.clone();
    app.on_chat_selected(move |account, jid| {
        *rt_sel
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        *et_sel
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        fs_sel
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
        MSG_PAGE_LIMIT.store(35, std::sync::atomic::Ordering::Relaxed);
        if let Some(app) = weak2.upgrade() {
            app.set_chat_loading_older(false);
            app.set_reply_text(SharedString::from(""));
            app.set_is_editing(false);
            app.set_forward_select_mode(false);
            app.set_forward_selected_count(0);
            app.set_chat_search_open(false);
            app.set_chat_search_query(SharedString::from(""));
            app.set_chat_search_count(SharedString::from(""));
            app.set_highlighted_msg_id(SharedString::from(""));
            app.set_group_feedback(SharedString::from(""));
            // Limpa resultado de IA da conversa anterior para não ficar preso ao trocar de chat
            app.set_ai_panel_open(false);
            app.set_ai_loading(false);
            app.set_ai_result_text(SharedString::from(""));
            app.set_ai_result_has_image(false);
            app.set_ai_result_error(SharedString::from(""));
            app.set_ai_security_warning(SharedString::from(""));
            app.set_ai_assistant_prompt(SharedString::from(""));
            app.set_ai_assistant_caption(SharedString::from(""));
            app.set_ai_provider_label(SharedString::from(""));
        }
        let account = account.to_string();
        let jid_string = jid.to_string();
        *cc.lock().unwrap_or_else(std::sync::PoisonError::into_inner) =
            (account.clone(), jid_string.clone());
        let Some(store) = acc_sel.store(&account) else {
            tracing::warn!("chat_selected em conta desconhecida: {account}");
            return;
        };
        let _ = store.kv_set("ui:last_chat", format!("{account}|{jid_string}").as_bytes());
        // media_dir por conta — avatares e downloads nunca cruzam contas
        let md = acc_sel
            .media_dir(&account)
            .unwrap_or_else(|| md_sel.clone());
        if let Some(app) = weak2.upgrade() {
            load_messages_into(&app, &store, &md, &jid_string);
            set_current_chat_header(&app, &store, &jid_string);
            apply_group_members_to_ui(&app, &gm_sel, &jid_string);
            app.set_current_chat_account(SharedString::from(account.as_str()));
            app.set_current_chat_via(SharedString::from(via_label(&acc_sel, &account)));
            app.set_current_chat_read_only(store.chat_is_read_only(&jid_string));
            app.set_slash_palette_open(false);
        }
        // só recarrega lista de conversas/abas se havia não-lidas nesta conversa
        let had_unread = store
            .chats_with_meta()
            .ok()
            .and_then(|list| list.into_iter().find(|c| c.jid == jid_string))
            .is_some_and(|c| c.unread > 0);
        if had_unread {
            let _ = store.chat_set_unread(&jid_string, 0);
            if let Some(app) = weak2.upgrade() {
                let active = app.get_active_account().to_string();
                reload_chats(&app, &acc_sel, &active, &ui_filter());
                reload_account_tabs(&app, &acc_sel);
            }
        }
        // só calcula cruzamento com outras contas se o painel lateral de perfil estiver aberto
        if let Some(app) = weak2.upgrade() {
            if app.get_profile_panel_open() {
                let cur_name = chat_display_name(&store, &jid);
                populate_profile_other_accounts(&app, &acc_sel, &account, &jid, &cur_name);
            }
        }
        let send_receipts = settings::AppSettings::load(&store).send_read_receipts;
        let backend = acc_sel.backend(&account);
        let wa = acc_sel.wa(&account);
        let store2 = Arc::clone(&store);
        let gm_bg = Arc::clone(&gm_sel);
        let notice_bg = notice_sel.clone();
        let jid_bg = jid_string;
        rt_read.spawn(async move {
            // leitura vai pela abstração — funciona igual nas duas plataformas
            if send_receipts {
                if let Some(backend) = &backend {
                    let ids = store2.unread_message_ids(&jid_bg, 50).unwrap_or_default();
                    if !ids.is_empty() {
                        let _ = backend.mark_read(&jid_bg, &ids).await;
                    }
                }
            }
            // membros de grupo e presença granulada são whatsapp-only;
            // download sob demanda de mídias funciona nas duas plataformas
            if let Some(client) = wa {
                if jid_bg.ends_with("@newsletter") {
                    if let Ok(loaded) = client.fetch_newsletter_messages(&jid_bg, 50).await {
                        if loaded > 0 {
                            let _ = notice_bg.send("reload-chat".to_string());
                        }
                    }
                }
                // baixa sob demanda mídias de HistorySync (imagens, áudios, figurinhas,
                // vídeos) visíveis nesta conversa que ainda não estão em disco
                let recent = store2
                    .messages_for_chat(&jid_bg, 40, None)
                    .unwrap_or_default();
                download_missing_wa_media(&client, &store2, &recent, &notice_bg, false).await;
                if let Ok(chat_jid) = jid_bg.parse::<rz_client::Jid>() {
                    if chat_jid.is_group() {
                        if let Ok(members) = rz_client::group_members(&client, &chat_jid).await {
                            let names = resolve_member_names(&client, &store2, &members);
                            gm_bg
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .insert(jid_bg.clone(), names);
                            let _ = notice_bg.send("group-members".to_string());
                        }
                    } else if chat_jid.server != "newsletter" {
                        let _ = rz_client::subscribe_presence(&client, &chat_jid).await;
                    }
                }
            } else if let Some(rz_hub::AccountBackend::Telegram(tg)) = &backend {
                let recent = store2
                    .messages_for_chat(&jid_bg, 40, None)
                    .unwrap_or_default();
                download_missing_tg_media(tg, &store2, &recent, &notice_bg).await;
            }
        });
    });

    let cc2 = Arc::clone(&current_chat);
    let send_tx2 = send_tx.clone();
    let rt_send = Arc::clone(&reply_target);
    let et_send = Arc::clone(&edit_target);
    let acc_send_edit = Arc::clone(&accounts);
    let rt_edit = rt_handle.clone();
    let notice_edit = notice_tx.clone();
    let weak_send = weak.clone();
    let cfg_send = Arc::clone(&settings);
    let ai_sess_send = Arc::clone(&ai_session);
    let ai_tx_send = ai_ui_tx.clone();
    let md_send = media_dir.clone();
    app.on_send_message(move |text| {
        let (cur_acc, jid) = cc2
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if jid.is_empty() {
            return;
        }
        if let Some(app) = weak_send.upgrade() {
            app.set_slash_palette_open(false);
        }
        let raw_text = text.to_string();
        // Bloqueia comandos `/` desconhecidos para nunca vazar erro de digitação (ex.: `/ia`) na conversa
        if raw_text.trim().starts_with('/') && ai::parse_slash_command(&raw_text).is_none() {
            let _ = notice_edit.send(
                "toast:Comando desconhecido — use o botão ✦ IA ou /ai, /ai-image-create, /agendar, /schedule"
                    .to_string(),
            );
            return;
        }
        // Comandos `/` (estilo Slack) funcionam inclusive em canais somente leitura
        if let Some(cmd) = ai::parse_slash_command(&raw_text) {
            match cmd {
                ai::SlashCommand::Ai {
                    provider,
                    model,
                    prompt,
                } => {
                    if prompt.trim().is_empty() {
                        let _ = notice_edit.send(
                            "toast:Use /ai <pergunta> (ou clique no botão ✦ IA)".to_string(),
                        );
                        return;
                    }
                    if let Some(app) = weak_send.upgrade() {
                        app.set_draft_text(SharedString::from(""));
                    }
                    let ai_cfg = cfg_send
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .ai_config();
                    let chat_ctx = acc_send_edit
                        .store(&cur_acc)
                        .map(|st| build_chat_context_for_ai(&st, &jid, 60))
                        .unwrap_or_default();
                    let turns = vec![ai::AiTurn {
                        role: "user".into(),
                        content: prompt.clone(),
                    }];
                    let req_id = {
                        let mut sess = ai_sess_send
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        let rid = sess.begin_request();
                        sess.provider.clone_from(&provider);
                        sess.model.clone_from(&model);
                        sess.chat_context.clone_from(&chat_ctx);
                        sess.turns.clone_from(&turns);
                        sess.last_prompt = prompt;
                        sess.use_context = true;
                        sess.last_text.clear();
                        sess.last_image_path = None;
                        sess.is_image_mode = false;
                        rid
                    };
                    let _ = ai_tx_send.send(AiUiEvent::Loading {
                        req_id,
                        label: format!(
                            "{}/{}",
                            ai_cfg.resolve_provider(provider.as_deref()),
                            ai_cfg.resolve_model(
                                &ai_cfg.resolve_provider(provider.as_deref()),
                                model.as_deref()
                            )
                        ),
                        open_inline_panel: true,
                    });
                    let ai_tx_bg = ai_tx_send.clone();
                    let sess_bg = Arc::clone(&ai_sess_send);
                    let jh = rt_edit.spawn(async move {
                        match ai::chat_completion(
                            &ai_cfg,
                            provider.as_deref(),
                            model.as_deref(),
                            &turns,
                            &chat_ctx,
                        )
                        .await
                        {
                            Ok(res) => {
                                {
                                    let mut s = sess_bg
                                        .lock()
                                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                                    if s.request_id != req_id {
                                        return;
                                    }
                                    s.turns.push(ai::AiTurn {
                                        role: "assistant".into(),
                                        content: res.text.clone(),
                                    });
                                    s.last_text.clone_from(&res.text);
                                    s.provider = Some(res.provider.clone());
                                    s.model = Some(res.model.clone());
                                }
                                let _ = ai_tx_bg.send(AiUiEvent::TextReady {
                                    req_id,
                                    label: format!("{}/{}", res.provider, res.model),
                                    text: res.text,
                                    warning: res.injection_warning,
                                    open_inline_panel: true,
                                });
                            }
                            Err(e) => {
                                let _ = ai_tx_bg.send(AiUiEvent::Error {
                                    req_id,
                                    message: e,
                                    open_inline_panel: true,
                                });
                            }
                        }
                    });
                    ai_sess_send
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .abort_handle = Some(jh.abort_handle());
                }
                ai::SlashCommand::AiImage {
                    provider,
                    model,
                    prompt,
                } => {
                    if prompt.trim().is_empty() {
                        let _ = notice_edit
                            .send("toast:Use /ai-image-create <descrição da imagem>".to_string());
                        return;
                    }
                    if let Some(app) = weak_send.upgrade() {
                        app.set_draft_text(SharedString::from(""));
                    }
                    let ai_cfg = cfg_send
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .ai_config();
                    let req_id = {
                        let mut sess = ai_sess_send
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        let rid = sess.begin_request();
                        sess.provider.clone_from(&provider);
                        sess.model.clone_from(&model);
                        sess.turns = vec![ai::AiTurn {
                            role: "user".into(),
                            content: prompt.clone(),
                        }];
                        sess.last_prompt.clone_from(&prompt);
                        sess.last_text.clear();
                        sess.last_image_path = None;
                        sess.is_image_mode = true;
                        rid
                    };
                    let _ = ai_tx_send.send(AiUiEvent::Loading {
                        req_id,
                        label: "gerando imagem…".into(),
                        open_inline_panel: true,
                    });
                    let ai_tx_bg = ai_tx_send.clone();
                    let sess_bg = Arc::clone(&ai_sess_send);
                    let out_dir = md_send.join("ai_generated");
                    let jh = rt_edit.spawn(async move {
                        match ai::generate_image(
                            &ai_cfg,
                            provider.as_deref(),
                            model.as_deref(),
                            &prompt,
                            &out_dir,
                        )
                        .await
                        {
                            Ok(img) => {
                                {
                                    let mut s = sess_bg
                                        .lock()
                                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                                    if s.request_id != req_id {
                                        return;
                                    }
                                    s.last_image_path = Some(img.path.clone());
                                    s.last_text.clone_from(&img.caption);
                                    s.provider = Some(img.provider.clone());
                                    s.model = Some(img.model.clone());
                                }
                                let _ = ai_tx_bg.send(AiUiEvent::ImageReady {
                                    req_id,
                                    label: format!("{}/{}", img.provider, img.model),
                                    path: img.path,
                                    open_inline_panel: true,
                                });
                            }
                            Err(e) => {
                                let _ = ai_tx_bg.send(AiUiEvent::Error {
                                    req_id,
                                    message: e,
                                    open_inline_panel: true,
                                });
                            }
                        }
                    });
                    ai_sess_send
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .abort_handle = Some(jh.abort_handle());
                }
                ai::SlashCommand::Schedule { interval, prompt } => {
                    if let Some(app) = weak_send.upgrade() {
                        if let Some(st) = acc_send_edit.store(&cur_acc) {
                            let ro = st.chat_is_read_only(&jid);
                            app.set_sched_job_read_chats(SharedString::from(jid.as_str()));
                            app.set_sched_job_write_chats(SharedString::from(if ro {
                                ""
                            } else {
                                jid.as_str()
                            }));
                            if let Some(iv) = interval {
                                app.set_sched_job_interval(SharedString::from(iv));
                            }
                            if let Some(pr) = prompt {
                                app.set_sched_job_prompt(SharedString::from(pr));
                            }
                            app.set_sched_job_feedback(SharedString::from(""));
                            reload_scheduled_jobs_ui(&app, &st);
                            app.set_scheduler_modal_open(true);
                        }
                    }
                }
                ai::SlashCommand::ScheduleMessage { when, body } => {
                    if let Some(st) = acc_send_edit.store(&cur_acc) {
                        if st.chat_is_read_only(&jid) {
                            let _ = notice_edit.send(
                                "toast:Canal somente leitura — não é possível agendar envio aqui"
                                    .to_string(),
                            );
                            return;
                        }
                        if when.is_empty() || body.is_empty() {
                            if let Some(app) = weak_send.upgrade() {
                                app.set_sched_msg_body(SharedString::from(body));
                                app.set_sched_msg_error(SharedString::from(""));
                                reload_scheduled_msgs_ui(&app, &st);
                                app.set_sched_msg_modal_open(true);
                            }
                            return;
                        }
                        let now = now_ts();
                        match scheduler::parse_schedule_datetime(&when, now) {
                            Ok(ts) => {
                                let _ = st.schedule_message_add(&cur_acc, &jid, &body, ts, now);
                                let _ = notice_edit.send(format!(
                                    "toast:Mensagem agendada para {}",
                                    scheduler::format_local_ts(ts)
                                ));
                            }
                            Err(e) => {
                                let _ = notice_edit.send(format!("toast:{e}"));
                            }
                        }
                    }
                }
            }
            return;
        }
        // Bloqueia envio normal em canais somente leitura (sem permissão de escrita)
        if let Some(st) = acc_send_edit.store(&cur_acc) {
            if st.chat_is_read_only(&jid) {
                let _ = notice_edit.send(
                    "toast:Canal somente leitura — use /ai para resumir ou buscar ofertas"
                        .to_string(),
                );
                return;
            }
        }
        // modo edição: o envio altera a mensagem original em vez de criar outra
        let taken_mid = et_send
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(mid) = taken_mid {
            if let Some(app) = weak_send.upgrade() {
                app.set_reply_text(SharedString::from(""));
                app.set_is_editing(false);
                app.set_draft_text(SharedString::from(""));
            }
            let text = raw_text;
            if text.trim().is_empty() {
                return;
            }
            let backend = acc_send_edit.backend(&cur_acc);
            let notice = notice_edit.clone();
            rt_edit.spawn(async move {
                if let Some(backend) = backend {
                    match backend.edit_message(&jid, &mid, &text).await {
                        Ok(()) => {
                            tracing::info!("edição enviada");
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
        if let Some(app) = weak_send.upgrade() {
            app.set_draft_text(SharedString::from(""));
        }
        let reply = rt_send
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        let _ = send_tx2.try_send((cur_acc, jid, raw_text, reply));
    });

    // Paleta de comandos `/` (estilo Slack) atualizada ao digitar no compositor
    let weak_draft = weak.clone();
    let cfg_draft = Arc::clone(&settings);
    app.on_draft_edited(move |text| {
        let Some(app) = weak_draft.upgrade() else {
            return;
        };
        let s = text.as_str();
        if !s.starts_with('/') || s.contains(' ') {
            app.set_slash_palette_open(false);
            return;
        }
        let q = s.to_ascii_lowercase();
        let cfg = cfg_draft
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let def_badge = format!("{}/{}", cfg.ai_default_provider, cfg.ai_default_model);
        let has_img = cfg.ai_config().has_image_capable_provider();
        drop(cfg);
        let mut all = vec![
            SlashCmdItem {
                command: SharedString::from("/ai"),
                template: SharedString::from("/ai "),
                description: SharedString::from("Perguntar à IA usando o padrão configurado"),
                badge: SharedString::from(def_badge),
            },
            SlashCmdItem {
                command: SharedString::from("/ai-model:<modelo>"),
                template: SharedString::from("/ai-model:gemini-2.5-flash "),
                description: SharedString::from("Escolher modelo específico na hora"),
                badge: SharedString::from("modelo"),
            },
            SlashCmdItem {
                command: SharedString::from("/ai-provider:<prov>"),
                template: SharedString::from("/ai-provider:gemini "),
                description: SharedString::from(
                    "Escolher provedor (openrouter, gemini, openai, groq)",
                ),
                badge: SharedString::from("provedor"),
            },
        ];
        if has_img {
            all.push(SlashCmdItem {
                command: SharedString::from("/ai-image-create"),
                template: SharedString::from("/ai-image-create "),
                description: SharedString::from(
                    "Gerar imagem com IA (pré-visualização antes de enviar)",
                ),
                badge: SharedString::from("imagem"),
            });
        }
        all.push(SlashCmdItem {
            command: SharedString::from("/schedule"),
            template: SharedString::from("/schedule "),
            description: SharedString::from("Agendar tarefa/resumo recorrente com permissões"),
            badge: SharedString::from("scheduler"),
        });
        if !app.get_current_chat_read_only() {
            all.push(SlashCmdItem {
                command: SharedString::from("/agendar"),
                template: SharedString::from("/agendar +30m "),
                description: SharedString::from("Agendar mensagem para horário específico"),
                badge: SharedString::from("horário"),
            });
        }
        let filtered: Vec<SlashCmdItem> = all
            .into_iter()
            .filter(|c| q == "/" || c.command.to_ascii_lowercase().starts_with(&q))
            .collect();
        app.set_slash_palette_open(!filtered.is_empty());
        app.set_slash_commands(ModelRc::new(VecModel::from(filtered)));
    });

    // Painel efêmero de IA: continuar/refinar, enviar aqui, enviar para outro chat, copiar, descartar
    let ai_sess_ref = Arc::clone(&ai_session);
    let ai_tx_ref = ai_ui_tx.clone();
    let cfg_ref = Arc::clone(&settings);
    let rt_ref = rt_handle.clone();
    let md_ref = media_dir.clone();
    app.on_ai_refine(move |follow_up| {
        let follow = follow_up.trim().to_string();
        if follow.is_empty() {
            return;
        }
        let ai_cfg = cfg_ref
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .ai_config();
        let (req_id, is_img, provider, model, turns, ctx) = {
            let mut s = ai_sess_ref
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let rid = s.begin_request();
            s.turns.push(ai::AiTurn {
                role: "user".into(),
                content: follow,
            });
            (
                rid,
                s.is_image_mode,
                s.provider.clone(),
                s.model.clone(),
                s.turns.clone(),
                s.chat_context.clone(),
            )
        };
        let _ = ai_tx_ref.send(AiUiEvent::Loading {
            req_id,
            label: "refinando…".into(),
            open_inline_panel: true,
        });
        let tx = ai_tx_ref.clone();
        let sess_bg = Arc::clone(&ai_sess_ref);
        let out_dir = md_ref.join("ai_generated");
        let jh = rt_ref.spawn(async move {
            if is_img {
                let combined_prompt = turns
                    .iter()
                    .map(|t| t.content.as_str())
                    .collect::<Vec<_>>()
                    .join(". Ajuste: ");
                match ai::generate_image(
                    &ai_cfg,
                    provider.as_deref(),
                    model.as_deref(),
                    &combined_prompt,
                    &out_dir,
                )
                .await
                {
                    Ok(img) => {
                        {
                            let mut s = sess_bg
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            if s.request_id != req_id {
                                return;
                            }
                            s.last_image_path = Some(img.path.clone());
                            s.last_text.clone_from(&img.caption);
                        }
                        let _ = tx.send(AiUiEvent::ImageReady {
                            req_id,
                            label: format!("{}/{}", img.provider, img.model),
                            path: img.path,
                            open_inline_panel: true,
                        });
                    }
                    Err(e) => {
                        {
                            let mut s = sess_bg
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            if s.request_id == req_id {
                                let _ = s.turns.pop();
                            }
                        }
                        let _ = tx.send(AiUiEvent::Error {
                            req_id,
                            message: e,
                            open_inline_panel: true,
                        });
                    }
                }
            } else {
                match ai::chat_completion(
                    &ai_cfg,
                    provider.as_deref(),
                    model.as_deref(),
                    &turns,
                    &ctx,
                )
                .await
                {
                    Ok(res) => {
                        {
                            let mut s = sess_bg
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            if s.request_id != req_id {
                                return;
                            }
                            s.turns.push(ai::AiTurn {
                                role: "assistant".into(),
                                content: res.text.clone(),
                            });
                            s.last_text.clone_from(&res.text);
                        }
                        let _ = tx.send(AiUiEvent::TextReady {
                            req_id,
                            label: format!("{}/{}", res.provider, res.model),
                            text: res.text,
                            warning: res.injection_warning,
                            open_inline_panel: true,
                        });
                    }
                    Err(e) => {
                        {
                            let mut s = sess_bg
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            if s.request_id == req_id {
                                let _ = s.turns.pop();
                            }
                        }
                        let _ = tx.send(AiUiEvent::Error {
                            req_id,
                            message: e,
                            open_inline_panel: true,
                        });
                    }
                }
            }
        });
        ai_sess_ref
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .abort_handle = Some(jh.abort_handle());
    });

    let ai_sess_sh = Arc::clone(&ai_session);
    let cc_aish = Arc::clone(&current_chat);
    let acc_aish = Arc::clone(&accounts);
    let send_tx_ai = send_tx.clone();
    let rt_aish = rt_handle.clone();
    let notice_aish = notice_tx.clone();
    let weak_aish = weak.clone();
    app.on_ai_send_here(move || {
        let (acc, jid) = cc_aish
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if jid.is_empty() {
            return;
        }
        if let Some(st) = acc_aish.store(&acc) {
            if st.chat_is_read_only(&jid) {
                let _ = notice_aish.send("toast:Canal somente leitura".to_string());
                return;
            }
        }
        let (img_path, mut text) = {
            let s = ai_sess_sh
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (s.last_image_path.clone(), s.last_text.clone())
        };
        if img_path.is_some() {
            if let Some(app) = weak_aish.upgrade() {
                text = app.get_ai_assistant_caption().to_string();
            }
        }
        dispatch_ai_payload_to_chat(
            &acc_aish,
            &send_tx_ai,
            &rt_aish,
            &notice_aish,
            acc,
            jid,
            img_path,
            text,
        );
        if let Some(app) = weak_aish.upgrade() {
            app.set_ai_panel_open(false);
        }
    });

    let weak_aiso = weak.clone();
    let acc_aiso = Arc::clone(&accounts);
    app.on_ai_open_send_other(move || {
        let Some(app) = weak_aiso.upgrade() else {
            return;
        };
        let mut targets = Vec::new();
        for entry in acc_aiso.entries() {
            if let Some(st) = acc_aiso.store(&entry.id) {
                if let Ok(chats) = st.chats_with_meta() {
                    for c in chats {
                        if c.jid == "status@broadcast" || st.chat_is_read_only(&c.jid) {
                            continue;
                        }
                        let name = chat_display_name(&st, &c.jid);
                        targets.push(AiTargetChatItem {
                            account: SharedString::from(entry.id.as_str()),
                            jid: SharedString::from(c.jid.as_str()),
                            name: SharedString::from(format!("[{}] {}", entry.label, name)),
                        });
                    }
                }
            }
        }
        app.set_ai_target_chats(ModelRc::new(VecModel::from(targets)));
        app.set_ai_target_modal_open(true);
    });

    let ai_sess_stc = Arc::clone(&ai_session);
    let acc_aistc = Arc::clone(&accounts);
    let send_tx_aistc = send_tx;
    let rt_aistc = rt_handle.clone();
    let notice_aistc = notice_tx.clone();
    let weak_aistc = weak.clone();
    app.on_ai_send_to_chat(move |acc, jid| {
        let (img_path, text) = {
            let s = ai_sess_stc
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (s.last_image_path.clone(), s.last_text.clone())
        };
        dispatch_ai_payload_to_chat(
            &acc_aistc,
            &send_tx_aistc,
            &rt_aistc,
            &notice_aistc,
            acc.to_string(),
            jid.to_string(),
            img_path,
            text,
        );
        if let Some(app) = weak_aistc.upgrade() {
            app.set_ai_panel_open(false);
        }
    });

    let ai_sess_cp = Arc::clone(&ai_session);
    let notice_aicp = notice_tx.clone();
    app.on_ai_copy_result(move || {
        let text = ai_sess_cp
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .last_text
            .clone();
        if !text.is_empty() {
            copy_to_clipboard(&text);
            let _ = notice_aicp.send("toast:Resposta da IA copiada".to_string());
        }
    });

    let weak_aid = weak.clone();
    let ai_sess_dis = Arc::clone(&ai_session);
    app.on_ai_dismiss(move || {
        ai_sess_dis
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .cancel_request();
        if let Some(app) = weak_aid.upgrade() {
            app.set_ai_panel_open(false);
            app.set_ai_loading(false);
        }
    });

    // Cancelamento de consulta de IA em voo
    let weak_aic = weak.clone();
    let ai_sess_can = Arc::clone(&ai_session);
    app.on_ai_cancel(move || {
        ai_sess_can
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .cancel_request();
        if let Some(app) = weak_aic.upgrade() {
            app.set_ai_loading(false);
            app.set_ai_result_error(SharedString::from("Consulta cancelada."));
        }
    });

    // Limpar completamente o estado do Modal/Painel Assistente de IA
    let weak_aiclr = weak.clone();
    let ai_sess_clr = Arc::clone(&ai_session);
    app.on_ai_clear(move || {
        {
            let mut s = ai_sess_clr
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            s.cancel_request();
            s.turns.clear();
            s.last_prompt.clear();
            s.last_text.clear();
            s.last_image_path = None;
            s.chat_context.clear();
        }
        if let Some(app) = weak_aiclr.upgrade() {
            app.set_ai_loading(false);
            app.set_ai_assistant_prompt(SharedString::from(""));
            app.set_ai_assistant_caption(SharedString::from(""));
            app.set_ai_result_text(SharedString::from(""));
            app.set_ai_result_has_image(false);
            app.set_ai_result_error(SharedString::from(""));
            app.set_ai_security_warning(SharedString::from(""));
            app.set_ai_provider_label(SharedString::from(""));
            app.set_ai_panel_open(false);
        }
    });

    // Inserir resposta da IA no compositor para revisão antes de enviar
    let weak_aiins = weak.clone();
    let ai_sess_ins = Arc::clone(&ai_session);
    app.on_ai_insert_composer(move || {
        let text = ai_sess_ins
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .last_text
            .clone();
        if !text.is_empty() {
            if let Some(app) = weak_aiins.upgrade() {
                app.set_draft_text(SharedString::from(text));
                app.set_ai_panel_open(false);
                app.set_ai_assistant_modal_open(false);
                app.set_focus_composer_seq(app.get_focus_composer_seq().wrapping_add(1));
            }
        }
    });

    // Modal Assistente de IA (fluxo amigável para texto e imagem)
    let ai_sess_run = Arc::clone(&ai_session);
    let ai_tx_run = ai_ui_tx.clone();
    let cfg_run = Arc::clone(&settings);
    let cc_run = Arc::clone(&current_chat);
    let acc_run = Arc::clone(&accounts);
    let rt_run = rt_handle.clone();
    let md_run = media_dir.clone();
    app.on_ai_assistant_run(move |mode, use_context, prompt| {
        let prompt_s = prompt.trim().to_string();
        if prompt_s.is_empty() {
            return;
        }
        let ai_cfg = cfg_run
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .ai_config();
        let (cur_acc, jid) = cc_run
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let chat_ctx = if mode == 0 && use_context && !jid.is_empty() {
            acc_run
                .store(&cur_acc)
                .map(|st| build_chat_context_for_ai(&st, &jid, 60))
                .unwrap_or_default()
        } else {
            String::new()
        };
        let is_img = mode == 1;
        let turns = vec![ai::AiTurn {
            role: "user".into(),
            content: prompt_s.clone(),
        }];
        let req_id = {
            let mut s = ai_sess_run
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let rid = s.begin_request();
            s.provider = None;
            s.model = None;
            s.chat_context.clone_from(&chat_ctx);
            s.turns.clone_from(&turns);
            s.last_prompt.clone_from(&prompt_s);
            s.use_context = use_context;
            s.last_text.clear();
            s.last_image_path = None;
            s.is_image_mode = is_img;
            rid
        };
        let prov_eff = ai_cfg.resolve_provider(None);
        let model_eff = if is_img {
            ai_cfg.resolve_image_model(&prov_eff, None)
        } else {
            ai_cfg.resolve_model(&prov_eff, None)
        };
        let _ = ai_tx_run.send(AiUiEvent::Loading {
            req_id,
            label: format!("{prov_eff}/{model_eff}"),
            open_inline_panel: false,
        });
        let tx = ai_tx_run.clone();
        let sess_bg = Arc::clone(&ai_sess_run);
        let out_dir = md_run.join("ai_generated");
        let jh = rt_run.spawn(async move {
            if is_img {
                match ai::generate_image(&ai_cfg, None, None, &prompt_s, &out_dir).await {
                    Ok(img) => {
                        {
                            let mut s = sess_bg
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            if s.request_id != req_id {
                                return;
                            }
                            s.last_image_path = Some(img.path.clone());
                            s.last_text.clone_from(&img.caption);
                            s.provider = Some(img.provider.clone());
                            s.model = Some(img.model.clone());
                        }
                        let _ = tx.send(AiUiEvent::ImageReady {
                            req_id,
                            label: format!("{}/{}", img.provider, img.model),
                            path: img.path,
                            open_inline_panel: false,
                        });
                    }
                    Err(e) => {
                        let _ = tx.send(AiUiEvent::Error {
                            req_id,
                            message: e,
                            open_inline_panel: false,
                        });
                    }
                }
            } else {
                match ai::chat_completion(&ai_cfg, None, None, &turns, &chat_ctx).await {
                    Ok(res) => {
                        {
                            let mut s = sess_bg
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            if s.request_id != req_id {
                                return;
                            }
                            s.turns.push(ai::AiTurn {
                                role: "assistant".into(),
                                content: res.text.clone(),
                            });
                            s.last_text.clone_from(&res.text);
                            s.provider = Some(res.provider.clone());
                            s.model = Some(res.model.clone());
                        }
                        let _ = tx.send(AiUiEvent::TextReady {
                            req_id,
                            label: format!("{}/{}", res.provider, res.model),
                            text: res.text,
                            warning: res.injection_warning,
                            open_inline_panel: false,
                        });
                    }
                    Err(e) => {
                        let _ = tx.send(AiUiEvent::Error {
                            req_id,
                            message: e,
                            open_inline_panel: false,
                        });
                    }
                }
            }
        });
        ai_sess_run
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .abort_handle = Some(jh.abort_handle());
    });

    // Tentar novamente a última consulta de IA
    let weak_airet = weak.clone();
    let ai_sess_ret = Arc::clone(&ai_session);
    app.on_ai_retry(move || {
        let (mode, use_ctx, prompt) = {
            let s = ai_sess_ret
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (
                i32::from(s.is_image_mode),
                s.use_context,
                s.last_prompt.clone(),
            )
        };
        if !prompt.is_empty() {
            if let Some(app) = weak_airet.upgrade() {
                app.invoke_ai_assistant_run(mode, use_ctx, SharedString::from(prompt));
            }
        }
    });

    // Carregar dinamicamente modelos disponíveis da API do provedor
    let weak_aifm = weak.clone();
    let ai_tx_fm = ai_ui_tx.clone();
    let rt_fm = rt_handle.clone();
    app.on_ai_fetch_models(move |prov, or_k, gem_k, oai_k, groq_k, cust_u, cust_k| {
        if let Some(app) = weak_aifm.upgrade() {
            app.set_ai_models_loading(true);
            app.set_ai_models_status(SharedString::from("Consultando modelos na API…"));
        }
        let cfg = ai::AiConfig {
            default_provider: ai::normalize_provider(prov.as_str()),
            default_model: String::new(),
            image_model: String::new(),
            openrouter_key: or_k.to_string(),
            gemini_key: gem_k.to_string(),
            openai_key: oai_k.to_string(),
            groq_key: groq_k.to_string(),
            custom_url: cust_u.to_string(),
            custom_key: cust_k.to_string(),
        };
        let prov_s = prov.to_string();
        let tx = ai_tx_fm.clone();
        rt_fm.spawn(async move {
            match ai::list_models(&cfg, Some(&prov_s)).await {
                Ok(all) => {
                    let mut text_models = Vec::new();
                    let mut image_models = Vec::new();
                    for m in all {
                        if m.is_image {
                            image_models.push(m);
                        } else {
                            text_models.push(m);
                        }
                    }
                    let status = format!(
                        "{} modelos de texto e {} modelos de imagem carregados de '{}'.",
                        text_models.len(),
                        image_models.len(),
                        prov_s
                    );
                    let _ = tx.send(AiUiEvent::ModelsLoaded {
                        text_models,
                        image_models,
                        status,
                    });
                }
                Err(e) => {
                    let _ = tx.send(AiUiEvent::ModelsLoaded {
                        text_models: Vec::new(),
                        image_models: Vec::new(),
                        status: format!("Erro ao carregar modelos: {e}"),
                    });
                }
            }
        });
    });

    // Testar conexão com provedor/modelo nas Configurações
    let weak_aitc = weak.clone();
    let ai_tx_tc = ai_ui_tx.clone();
    let rt_tc = rt_handle.clone();
    app.on_ai_test_connection(
        move |prov, model, or_k, gem_k, oai_k, groq_k, cust_u, cust_k| {
            if let Some(app) = weak_aitc.upgrade() {
                app.set_ai_testing_conn(true);
                app.set_cfg_ai_feedback(SharedString::from("Testando conexão…"));
                app.set_cfg_ai_feedback_is_error(false);
            }
            let cfg = ai::AiConfig {
                default_provider: ai::normalize_provider(prov.as_str()),
                default_model: model.to_string(),
                image_model: String::new(),
                openrouter_key: or_k.to_string(),
                gemini_key: gem_k.to_string(),
                openai_key: oai_k.to_string(),
                groq_key: groq_k.to_string(),
                custom_url: cust_u.to_string(),
                custom_key: cust_k.to_string(),
            };
            let prov_s = prov.to_string();
            let model_s = model.to_string();
            let tx = ai_tx_tc.clone();
            rt_tc.spawn(async move {
                let m_opt = if model_s.trim().is_empty() {
                    None
                } else {
                    Some(model_s.as_str())
                };
                match ai::test_connection(&cfg, Some(&prov_s), m_opt).await {
                    Ok(msg) => {
                        let _ = tx.send(AiUiEvent::TestConnResult {
                            ok: true,
                            message: msg,
                        });
                    }
                    Err(e) => {
                        let _ = tx.send(AiUiEvent::TestConnResult {
                            ok: false,
                            message: e,
                        });
                    }
                }
            });
        },
    );

    // Mídia recente clicável no painel lateral + Galeria de mídia da conversa
    let weak_pm = weak.clone();
    app.on_open_profile_media(move |kind, path| {
        let p = PathBuf::from(path.as_str());
        if !p.exists() {
            return;
        }
        if matches!(kind.as_str(), "image" | "sticker") {
            if let (Some(app), Ok(img)) = (weak_pm.upgrade(), slint::Image::load_from_path(&p)) {
                app.set_lightbox_image(img);
                app.set_lightbox_open(true);
            }
        } else {
            media_io::open_with_os(path.as_str());
        }
    });

    let weak_gal = weak.clone();
    let cc_gal = Arc::clone(&current_chat);
    let acc_gal = Arc::clone(&accounts);
    app.on_open_media_gallery(move || {
        let Some(app) = weak_gal.upgrade() else {
            return;
        };
        let (acc, jid) = cc_gal
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if let Some(st) = acc_gal.store(&acc) {
            app.set_media_gallery_filter(SharedString::from(""));
            app.set_media_gallery_query(SharedString::from(""));
            load_media_gallery_into(&app, &st, &jid, "", "");
            app.set_media_gallery_open(true);
        }
    });

    let weak_galf = weak.clone();
    let cc_galf = Arc::clone(&current_chat);
    let acc_galf = Arc::clone(&accounts);
    app.on_filter_media_gallery(move |kind, query| {
        let Some(app) = weak_galf.upgrade() else {
            return;
        };
        let (acc, jid) = cc_galf
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if let Some(st) = acc_galf.store(&acc) {
            load_media_gallery_into(&app, &st, &jid, kind.as_str(), query.as_str());
        }
    });

    let weak_galo = weak.clone();
    let cc_galo = Arc::clone(&current_chat);
    let acc_galo = Arc::clone(&accounts);
    let rt_galo = rt_handle.clone();
    let notice_galo = notice_tx.clone();
    app.on_gallery_open_item(move |msg_id, kind, path| {
        let p = PathBuf::from(path.as_str());
        if p.exists() {
            if matches!(kind.as_str(), "image" | "sticker") {
                if let (Some(app), Ok(img)) =
                    (weak_galo.upgrade(), slint::Image::load_from_path(&p))
                {
                    app.set_lightbox_image(img);
                    app.set_lightbox_open(true);
                }
            } else {
                media_io::open_with_os(path.as_str());
            }
            return;
        }
        // baixa sob demanda se ainda não está no disco
        let (acc, jid) = cc_galo
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let backend = acc_galo.backend(&acc);
        let mid = msg_id.to_string();
        let notice = notice_galo.clone();
        rt_galo.spawn(async move {
            if let Some(b) = backend {
                match b.download_media(&jid, &mid).await {
                    Ok(dl) => {
                        media_io::open_with_os(&dl);
                        let _ = notice.send("toast:Mídia baixada".to_string());
                    }
                    Err(e) => {
                        let _ = notice.send(format!("toast:Falha ao baixar mídia: {e}"));
                    }
                }
            }
        });
    });

    let cc_gals = Arc::clone(&current_chat);
    let acc_gals = Arc::clone(&accounts);
    let rt_gals = rt_handle.clone();
    let notice_gals = notice_tx.clone();
    app.on_gallery_save_item(move |msg_id, kind, path| {
        let (acc, jid) = cc_gals
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let p = PathBuf::from(path.as_str());
        let backend = acc_gals.backend(&acc);
        let mid = msg_id.to_string();
        let kind_s = kind.to_string();
        let notice = notice_gals.clone();
        rt_gals.spawn(async move {
            let src = if p.exists() {
                p
            } else if let Some(b) = backend {
                match b.download_media(&jid, &mid).await {
                    Ok(dl) => PathBuf::from(dl),
                    Err(e) => {
                        let _ = notice.send(format!("toast:Falha ao baixar: {e}"));
                        return;
                    }
                }
            } else {
                let _ = notice.send("toast:Arquivo não disponível localmente".to_string());
                return;
            };
            let fname = src
                .file_name()
                .and_then(|s| s.to_str())
                .map_or_else(|| format!("pulso_{kind_s}"), str::to_string);
            let saved = tokio::task::spawn_blocking(move || {
                let dest = rfd::FileDialog::new().set_file_name(&fname).save_file()?;
                std::fs::copy(&src, &dest).ok().map(|_| dest)
            })
            .await
            .ok()
            .flatten();
            if saved.is_some() {
                let _ = notice.send("toast:Mídia salva com sucesso".to_string());
            }
        });
    });

    // Mensagens agendadas (modal + criação + cancelamento)
    let weak_sm = weak.clone();
    let cc_sm = Arc::clone(&current_chat);
    let acc_sm = Arc::clone(&accounts);
    app.on_open_sched_msg_modal(move || {
        let Some(app) = weak_sm.upgrade() else {
            return;
        };
        let (acc, _jid) = cc_sm
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if let Some(st) = acc_sm.store(&acc) {
            let draft = app.get_draft_text();
            if !draft.is_empty() {
                app.set_sched_msg_body(draft);
            }
            app.set_sched_msg_error(SharedString::from(""));
            reload_scheduled_msgs_ui(&app, &st);
            app.set_sched_msg_modal_open(true);
        }
    });

    let weak_smc = weak.clone();
    let cc_smc = Arc::clone(&current_chat);
    let acc_smc = Arc::clone(&accounts);
    let notice_smc = notice_tx.clone();
    app.on_create_sched_msg(move |when, body| {
        let Some(app) = weak_smc.upgrade() else {
            return;
        };
        let (acc, jid) = cc_smc
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let Some(st) = acc_smc.store(&acc) else {
            return;
        };
        if st.chat_is_read_only(&jid) {
            app.set_sched_msg_error(SharedString::from("Canal somente leitura"));
            return;
        }
        let body_s = body.trim().to_string();
        if body_s.is_empty() {
            app.set_sched_msg_error(SharedString::from("Digite a mensagem a agendar"));
            return;
        }
        let now = now_ts();
        match scheduler::parse_schedule_datetime(when.as_str(), now) {
            Ok(ts) => {
                let _ = st.schedule_message_add(&acc, &jid, &body_s, ts, now);
                app.set_sched_msg_body(SharedString::from(""));
                app.set_draft_text(SharedString::from(""));
                app.set_sched_msg_error(SharedString::from(""));
                reload_scheduled_msgs_ui(&app, &st);
                let _ = notice_smc.send(format!(
                    "toast:Agendada para {}",
                    scheduler::format_local_ts(ts)
                ));
            }
            Err(e) => {
                app.set_sched_msg_error(SharedString::from(e));
            }
        }
    });

    let weak_smd = weak.clone();
    let cc_smd = Arc::clone(&current_chat);
    let acc_smd = Arc::clone(&accounts);
    app.on_cancel_sched_msg(move |id| {
        let (acc, _) = cc_smd
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if let (Some(app), Some(st)) = (weak_smd.upgrade(), acc_smd.store(&acc)) {
            let _ = st.scheduled_message_delete(i64::from(id));
            reload_scheduled_msgs_ui(&app, &st);
        }
    });

    // Scheduler de automações de IA (com permissões explícitas de leitura/escrita)
    let weak_sj = weak.clone();
    let cc_sj = Arc::clone(&current_chat);
    let acc_sj = Arc::clone(&accounts);
    let store_sj_def = Arc::clone(&store);
    app.on_open_scheduler_modal(move || {
        let Some(app) = weak_sj.upgrade() else {
            return;
        };
        let (acc, jid) = cc_sj
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let st = acc_sj
            .store(&acc)
            .unwrap_or_else(|| Arc::clone(&store_sj_def));
        if !jid.is_empty() && app.get_sched_job_read_chats().is_empty() {
            app.set_sched_job_read_chats(SharedString::from(jid.as_str()));
            if !st.chat_is_read_only(&jid) {
                app.set_sched_job_write_chats(SharedString::from(jid.as_str()));
            }
        }
        app.set_sched_job_feedback(SharedString::from(""));
        reload_scheduled_jobs_ui(&app, &st);
        app.set_scheduler_modal_open(true);
    });

    let weak_sjc = weak.clone();
    let cc_sjc = Arc::clone(&current_chat);
    let acc_sjc = Arc::clone(&accounts);
    let store_sjc_def = Arc::clone(&store);
    app.on_create_scheduled_job(
        move |name, interval, prompt, provider, model, read_csv, write_csv| {
            let Some(app) = weak_sjc.upgrade() else {
                return;
            };
            let (acc, _) = cc_sjc
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            let st = acc_sjc
                .store(&acc)
                .unwrap_or_else(|| Arc::clone(&store_sjc_def));
            let prompt_s = prompt.trim().to_string();
            if prompt_s.is_empty() {
                app.set_sched_job_feedback(SharedString::from("Informe o prompt da tarefa"));
                return;
            }
            let (sched_label, interval_secs) =
                match scheduler::parse_interval_secs(interval.as_str()) {
                    Ok(v) => v,
                    Err(e) => {
                        app.set_sched_job_feedback(SharedString::from(e));
                        return;
                    }
                };
            let read_chats: Vec<String> = read_csv
                .split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect();
            let write_chats: Vec<String> = write_csv
                .split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect();
            let job_name = if name.trim().is_empty() {
                "Automação IA".to_string()
            } else {
                name.trim().to_string()
            };
            let next_run = now_ts() + interval_secs;
            if let Err(e) = st.scheduled_job_add(
                &job_name,
                &sched_label,
                interval_secs,
                next_run,
                &prompt_s,
                provider.trim(),
                model.trim(),
                &read_chats,
                &write_chats,
            ) {
                app.set_sched_job_feedback(SharedString::from(format!("Erro: {e}")));
                return;
            }
            app.set_sched_job_name(SharedString::from(""));
            app.set_sched_job_prompt(SharedString::from(""));
            app.set_sched_job_feedback(SharedString::from("Tarefa agendada criada"));
            reload_scheduled_jobs_ui(&app, &st);
        },
    );

    let weak_sjt = weak.clone();
    let cc_sjt = Arc::clone(&current_chat);
    let acc_sjt = Arc::clone(&accounts);
    let store_sjt_def = Arc::clone(&store);
    app.on_toggle_scheduled_job(move |id, enabled| {
        let (acc, _) = cc_sjt
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let st = acc_sjt
            .store(&acc)
            .unwrap_or_else(|| Arc::clone(&store_sjt_def));
        let _ = st.scheduled_job_set_enabled(i64::from(id), enabled);
        if let Some(app) = weak_sjt.upgrade() {
            reload_scheduled_jobs_ui(&app, &st);
        }
    });

    let weak_sjd = weak.clone();
    let cc_sjd = Arc::clone(&current_chat);
    let acc_sjd = Arc::clone(&accounts);
    let store_sjd_def = Arc::clone(&store);
    app.on_delete_scheduled_job(move |id| {
        let (acc, _) = cc_sjd
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let st = acc_sjd
            .store(&acc)
            .unwrap_or_else(|| Arc::clone(&store_sjd_def));
        let _ = st.scheduled_job_delete(i64::from(id));
        if let Some(app) = weak_sjd.upgrade() {
            reload_scheduled_jobs_ui(&app, &st);
        }
    });

    let cc_sjr = Arc::clone(&current_chat);
    let acc_sjr = Arc::clone(&accounts);
    let store_sjr_def = Arc::clone(&store);
    let cfg_sjr = Arc::clone(&settings);
    let rt_sjr = rt_handle.clone();
    let notice_sjr = notice_tx.clone();
    let ai_tx_sjr = ai_ui_tx.clone();
    app.on_run_scheduled_job_now(move |id| {
        let (acc, _) = cc_sjr
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let st = acc_sjr
            .store(&acc)
            .unwrap_or_else(|| Arc::clone(&store_sjr_def));
        let jobs = st.scheduled_jobs_list().unwrap_or_default();
        let Some(job) = jobs.into_iter().find(|j| j.id == i64::from(id)) else {
            return;
        };
        let ai_cfg = cfg_sjr
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .ai_config();
        let acc_bg = Arc::clone(&acc_sjr);
        let notice = notice_sjr.clone();
        let ai_tx = ai_tx_sjr.clone();
        rt_sjr.spawn(async move {
            execute_scheduled_job(&acc_bg, &acc, &st, &ai_cfg, &job, &notice).await;
            let _ = ai_tx.send(AiUiEvent::RefreshScheduler);
        });
    });

    // Loop em segundo plano (a cada 15s) para disparar mensagens agendadas e tarefas do scheduler
    {
        let acc_bg = Arc::clone(&accounts);
        let cfg_bg = Arc::clone(&settings);
        let notice_bg = notice_tx.clone();
        let ai_tx_bg = ai_ui_tx;
        rt_handle.spawn(async move {
            let mut ticker = tokio::time::interval(std::time::Duration::from_secs(15));
            ticker.tick().await;
            loop {
                ticker.tick().await;
                let now = now_ts();
                let ai_cfg = cfg_bg
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .ai_config();
                for entry in acc_bg.entries() {
                    let Some(st) = acc_bg.store(&entry.id) else {
                        continue;
                    };
                    // 1) Mensagens agendadas vencidas
                    if let Ok(due_msgs) = st.scheduled_messages_due(now) {
                        for sm in due_msgs {
                            if st.chat_is_read_only(&sm.chat_jid) {
                                let _ = st.scheduled_message_set_status(
                                    sm.id,
                                    "failed",
                                    Some("canal somente leitura"),
                                );
                                continue;
                            }
                            if let Some(backend) = acc_bg.backend(&sm.account) {
                                match backend.send_text(&sm.chat_jid, &sm.body).await {
                                    Ok(_) => {
                                        let _ =
                                            st.scheduled_message_set_status(sm.id, "sent", None);
                                        let _ = notice_bg.send("reload-chat".to_string());
                                        let _ = notice_bg
                                            .send("toast:Mensagem agendada enviada".to_string());
                                    }
                                    Err(e) => {
                                        let msg = e.to_string();
                                        let _ = st.scheduled_message_set_status(
                                            sm.id,
                                            "failed",
                                            Some(&msg),
                                        );
                                    }
                                }
                            }
                        }
                    }
                    // 2) Tarefas recorrentes do scheduler vencidas (em paralelo para não bloquear o loop)
                    if let Ok(due_jobs) = st.scheduled_jobs_due(now) {
                        for job in due_jobs {
                            let acc_j = Arc::clone(&acc_bg);
                            let entry_id = entry.id.clone();
                            let st_j = Arc::clone(&st);
                            let cfg_j = ai_cfg.clone();
                            let notice_j = notice_bg.clone();
                            let ai_tx_j = ai_tx_bg.clone();
                            tokio::spawn(async move {
                                execute_scheduled_job(
                                    &acc_j, &entry_id, &st_j, &cfg_j, &job, &notice_j,
                                )
                                .await;
                                let _ = ai_tx_j.send(AiUiEvent::RefreshScheduler);
                            });
                        }
                    }
                }
            }
        });
    }

    // menu de ações da bolha: responder / encaminhar / fixar / reagir / copiar / editar / apagar
    let weak_bc = weak.clone();
    let rt_bc = Arc::clone(&reply_target);
    let et_bc = Arc::clone(&edit_target);
    let fs_bc = Arc::clone(&forward_selected);
    let cc_bc = Arc::clone(&current_chat);
    let acc_act = Arc::clone(&accounts);
    let rt_act = rt_handle.clone();
    let notice_act = notice_tx.clone();
    app.on_message_action(move |msg_id, action, arg| {
        let (cur_acc, chat) = cc_bc
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        // a mensagem mora no store da conta da conversa aberta — não no da
        // conta padrão, senão ações em outras contas falhariam silenciosas
        let Some(store_bc) = acc_act.store(&cur_acc) else {
            return;
        };
        let Ok(Some(m)) = store_bc.message_by_id(msg_id.as_str()) else {
            return;
        };
        match action.as_str() {
            "reply" => {
                *et_bc
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
                *rt_bc
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) =
                    Some((m.msg_id.clone(), m.sender.clone()));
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
                *rt_bc
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
                *et_bc
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
                let count = {
                    let mut sel = fs_bc
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if !sel.contains(&m.msg_id) {
                        sel.push(m.msg_id);
                    }
                    sel.len()
                };
                if let Some(app) = weak_bc.upgrade() {
                    app.set_is_editing(false);
                    app.set_forward_select_mode(true);
                    app.set_forward_selected_count(count as i32);
                    app.set_reply_text(SharedString::from(forward_banner_text(count)));
                    sync_selected_flags(
                        &app,
                        &fs_bc
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner),
                    );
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
                let backend = acc_act.backend(&cur_acc);
                let notice = notice_act.clone();
                let mid = m.msg_id;
                let chat2 = chat;
                rt_act.spawn(async move {
                    if let Some(backend) = backend {
                        match backend.send_reaction(&chat2, &mid, &emoji).await {
                            Ok(()) => {
                                tracing::info!("reação enviada");
                                let _ = notice.send("reload-chat".to_string());
                            }
                            Err(e) => tracing::warn!("falha reação: {e}"),
                        }
                    }
                });
            }
            "copy" => {
                if let Some(body) = m.body {
                    copy_to_clipboard(&body);
                    let _ = notice_act.send("toast:Mensagem copiada".to_string());
                }
            }
            "edit" => {
                *rt_bc
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
                *et_bc
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(m.msg_id.clone());
                let body = m.body.unwrap_or_default();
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
                    let mut sel = fs_bc
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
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
                let backend = acc_act.backend(&cur_acc);
                let notice = notice_act.clone();
                let mid = m.msg_id;
                let chat2 = chat;
                rt_act.spawn(async move {
                    if let Some(backend) = backend {
                        match backend
                            .delete_messages(&chat2, std::slice::from_ref(&mid), true)
                            .await
                        {
                            Ok(()) => {
                                tracing::info!("revogação enviada");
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
    let acc_ty = Arc::clone(&accounts);
    let rt_ty = rt_handle.clone();
    let cfg_ty = Arc::clone(&settings);
    let last_typing = Arc::new(std::sync::Mutex::new(
        std::time::Instant::now()
            .checked_sub(std::time::Duration::from_secs(10))
            .unwrap_or_else(std::time::Instant::now),
    ));
    app.on_composing(move || {
        let (cur_acc, jid) = cc_ty
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if jid.is_empty() {
            return;
        }
        let send_typing = acc_ty.store(&cur_acc).map_or_else(
            || {
                cfg_ty
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .send_typing_indicator
            },
            |st| settings::AppSettings::load(&st).send_typing_indicator,
        );
        if !send_typing {
            return;
        }
        {
            let mut last = last_typing
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if last.elapsed().as_secs() < 4 {
                return;
            }
            *last = std::time::Instant::now();
        }
        let backend = acc_ty.backend(&cur_acc);
        rt_ty.spawn(async move {
            if let Some(backend) = backend {
                let _ = backend.set_typing(&jid, false).await;
            }
        });
    });

    // ✕ do banner cancela resposta, edição ou seleção de encaminhamento
    let rt_clear = Arc::clone(&reply_target);
    let et_clear = Arc::clone(&edit_target);
    let fs_clear = Arc::clone(&forward_selected);
    let weak_clear = weak.clone();
    app.on_clear_reply(move || {
        *rt_clear
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        let editing = et_clear
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
            .is_some();
        fs_clear
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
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
            let mut sel = fs_tog
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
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
        let ids = fs_open
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if ids.is_empty() {
            return;
        }
        let preview = if ids.len() == 1 {
            store_fwo.message_by_id(&ids[0]).ok().flatten().map_or_else(
                || "1 mensagem selecionada".into(),
                |m| {
                    preview_text(&m.kind, m.body.as_deref())
                        .chars()
                        .take(80)
                        .collect::<String>()
                },
            )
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
    // player inline de vídeo compartilhado entre Status e modal de vídeos no chat
    let story_video = video_player::VideoPlayer::new();

    let sv_chat_play = story_video.clone();
    app.on_play_media(move |msg_id, path| {
        let path_str = path.to_string();
        let is_video_file = std::path::Path::new(&path_str)
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|ext| {
                ext.eq_ignore_ascii_case("mp4")
                    || ext.eq_ignore_ascii_case("mov")
                    || ext.eq_ignore_ascii_case("mkv")
                    || ext.eq_ignore_ascii_case("webm")
            });
        if is_video_file && std::path::Path::new(&path_str).exists() {
            // para qualquer áudio em reprodução e abre o vídeo inline no app
            mp_play
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .stop();
            if let Some(app) = weak_play.upgrade() {
                app.set_playing_msg_id(SharedString::from(""));
                app.set_playing_progress(0.0);
                app.set_playing_time(SharedString::from(""));
            }
            sv_chat_play.play_modal(weak_play.clone(), path_str, 0.0, false);
            return;
        }
        let now_playing = mp_play
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .toggle(msg_id.as_str(), path_str.as_str());
        if let Some(app) = weak_play.upgrade() {
            app.set_playing_msg_id(SharedString::from(now_playing.as_str()));
            if now_playing.is_empty() {
                app.set_playing_progress(0.0);
                app.set_playing_time(SharedString::from(""));
            }
        }
    });

    let sv_vm_close = story_video.clone();
    let weak_vm_close = weak.clone();
    app.on_video_modal_close(move || {
        sv_vm_close.stop(Some(&weak_vm_close));
    });

    // Áudio de figurinhas (botão unmute/mute): toca somente o áudio sem abrir modal de vídeo
    let mp_sticker = Arc::clone(&media_player);
    let weak_sticker = weak.clone();
    app.on_play_sticker_audio(move |msg_id, path| {
        let path_str = path.to_string();
        if path_str.is_empty() || !std::path::Path::new(&path_str).exists() {
            return;
        }
        let now_playing = mp_sticker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .toggle(msg_id.as_str(), path_str.as_str());
        if let Some(app) = weak_sticker.upgrade() {
            app.set_playing_msg_id(SharedString::from(now_playing.as_str()));
            if now_playing.is_empty() {
                app.set_playing_progress(0.0);
                app.set_playing_time(SharedString::from(""));
            }
        }
    });

    // Fixar / desafixar conversa (topo da lista + sync remoto no Telegram)
    let acc_pin = Arc::clone(&accounts);
    let weak_pin = weak.clone();
    let rt_pin = rt_handle.clone();
    let notice_pin = notice_tx.clone();
    app.on_chat_toggle_pin(move |account, jid| {
        let acc = account.to_string();
        let jid_s = jid.to_string();
        if acc.is_empty() || jid_s.is_empty() {
            return;
        }
        let Some(store_p) = acc_pin.store(&acc) else {
            return;
        };
        let (was_pinned, _) = store_p.chat_meta(&jid_s).unwrap_or((false, 0));
        let next = !was_pinned;
        let _ = store_p.chat_set_pinned(&jid_s, next);
        if let Some(app) = weak_pin.upgrade() {
            if app.get_current_chat_account().as_str() == acc.as_str()
                && app.get_current_chat_jid().as_str() == jid_s.as_str()
            {
                app.set_current_chat_pinned(next);
            }
            let active = app.get_active_account().to_string();
            reload_chats(&app, &acc_pin, &active, &ui_filter());
        }
        let hub_p = Arc::clone(&acc_pin.hub);
        let notice = notice_pin.clone();
        rt_pin.spawn(async move {
            let _ = hub_p.set_chat_pinned(Some(&acc), &jid_s, next).await;
            let _ = notice.send("reload-chats".to_string());
        });
    });

    // Silenciar / ativar notificações de uma conversa (0 = ativar, >0 = segundos, -1 = sempre)
    let acc_mute = Arc::clone(&accounts);
    let weak_mute = weak.clone();
    let rt_mute = rt_handle.clone();
    let notice_mute = notice_tx.clone();
    app.on_chat_set_mute(move |account, jid, secs| {
        let acc = account.to_string();
        let jid_s = jid.to_string();
        if acc.is_empty() || jid_s.is_empty() {
            return;
        }
        let Some(store_m) = acc_mute.store(&acc) else {
            return;
        };
        let until = match secs.cmp(&0) {
            std::cmp::Ordering::Equal => 0,
            std::cmp::Ordering::Less => i64::MAX,
            std::cmp::Ordering::Greater => now_ts().saturating_add(i64::from(secs)),
        };
        let _ = store_m.chat_set_mute(&jid_s, until);
        if let Some(app) = weak_mute.upgrade() {
            if app.get_current_chat_account().as_str() == acc.as_str()
                && app.get_current_chat_jid().as_str() == jid_s.as_str()
            {
                app.set_current_chat_muted(until > now_ts());
            }
            let active = app.get_active_account().to_string();
            reload_chats(&app, &acc_mute, &active, &ui_filter());
        }
        let hub_m = Arc::clone(&acc_mute.hub);
        let notice = notice_mute.clone();
        rt_mute.spawn(async move {
            let _ = hub_m.set_chat_mute(Some(&acc), &jid_s, until).await;
            let _ = notice.send("reload-chats".to_string());
        });
    });

    // Transcrição de áudio sob demanda (Híbrido: TG nativo -> API -> Whisper Local Offline)
    let acc_tr = Arc::clone(&accounts);
    let cc_tr = Arc::clone(&current_chat);
    let cfg_tr = Arc::clone(&settings);
    let rt_tr = rt_handle.clone();
    let weak_tr = weak.clone();
    let notice_tr = notice_tx.clone();
    app.on_transcribe_audio(move |msg_id, path| {
        let mid = msg_id.to_string();
        let path_str = path.to_string();
        let (acc, chat_jid) = cc_tr
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if acc.is_empty() || chat_jid.is_empty() || mid.is_empty() {
            return;
        }
        let Some(store_t) = acc_tr.store(&acc) else {
            return;
        };
        // já existe em cache?
        if let Ok(Some(_)) = store_t.get_transcription(&chat_jid, &mid) {
            if let Some(app) = weak_tr.upgrade() {
                let md = acc_tr.media_dir(&acc).unwrap_or_default();
                load_messages_into(&app, &store_t, &md, &chat_jid);
            }
            return;
        }
        {
            let mut set = TRANSCRIBING_MSGS
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !set.insert(mid.clone()) {
                return;
            }
        }
        if let Some(app) = weak_tr.upgrade() {
            let md = acc_tr.media_dir(&acc).unwrap_or_default();
            load_messages_into(&app, &store_t, &md, &chat_jid);
        }

        let stt_cfg = cfg_tr
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .transcribe_config();
        let backend = acc_tr.backend(&acc);
        let notice = notice_tr.clone();
        rt_tr.spawn(async move {
            let mut resolved: Option<String> = None;
            let mut last_err: Option<String> = None;
            let mut audio_path = PathBuf::from(&path_str);
            let mut downloaded_checked = false;

            let steps: Vec<&'static str> = match stt_cfg.mode {
                1 => vec!["local"],
                2 => vec!["api"],
                _ => stt_cfg.hybrid_steps(),
            };

            for step in steps {
                if resolved.is_some() {
                    break;
                }
                match step {
                    "telegram" => {
                        if let Some(AccountBackend::Telegram(ref tg)) = backend {
                            if let Ok(num_id) = mid.parse::<i32>() {
                                match tg.transcribe_audio(&chat_jid, num_id).await {
                                    Ok(Some(text)) if !text.trim().is_empty() => {
                                        resolved = Some(text);
                                    }
                                    Ok(_) => {
                                        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                                        if let Ok(Some(t)) =
                                            store_t.get_transcription(&chat_jid, &mid)
                                        {
                                            resolved = Some(t);
                                        }
                                    }
                                    Err(e) => {
                                        tracing::debug!(
                                            "TG transcribeAudio indisponível, usando fallback: {e}"
                                        );
                                    }
                                }
                            }
                        }
                    }
                    "api" => {
                        if stt_cfg.mode == 0 && stt_cfg.effective_api_key().is_empty() {
                            continue;
                        }
                        if !downloaded_checked && !audio_path.exists() {
                            downloaded_checked = true;
                            if let Some(ref b) = backend {
                                if let Ok(dl) = b.download_media(&chat_jid, &mid).await {
                                    audio_path = PathBuf::from(dl);
                                }
                            }
                        }
                        if audio_path.exists() {
                            match transcribe::transcribe_via_api(&audio_path, &stt_cfg).await {
                                Ok(t) => resolved = Some(t),
                                Err(e) => last_err = Some(e),
                            }
                        } else {
                            last_err = Some("arquivo de áudio ainda não baixado".into());
                        }
                    }
                    "local" => {
                        if !downloaded_checked && !audio_path.exists() {
                            downloaded_checked = true;
                            if let Some(ref b) = backend {
                                if let Ok(dl) = b.download_media(&chat_jid, &mid).await {
                                    audio_path = PathBuf::from(dl);
                                }
                            }
                        }
                        if audio_path.exists() {
                            let notice_s = notice.clone();
                            match transcribe::transcribe_local_whisper(
                                &audio_path,
                                &models_dir(),
                                &stt_cfg.language,
                                move |status| {
                                    let _ = notice_s.send(format!("toast:{status}"));
                                },
                            )
                            .await
                            {
                                Ok(t) => resolved = Some(t),
                                Err(e) => last_err = Some(e),
                            }
                        } else {
                            last_err = Some("arquivo de áudio ainda não baixado".into());
                        }
                    }
                    _ => {}
                }
            }

            TRANSCRIBING_MSGS
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&mid);

            if let Some(text) = resolved {
                let _ = store_t.save_transcription(&chat_jid, &mid, &text, now_ts());
                let _ = notice.send("reload-chat".to_string());
            } else if let Some(err) = last_err {
                let _ = notice.send(format!("toast:Transcrição: {err}"));
                let _ = notice.send("reload-chat".to_string());
            }
        });
    });

    // Abrir modal de perfil ao clicar em uma menção (@Nome)
    let acc_mp = Arc::clone(&accounts);
    let cc_mp = Arc::clone(&current_chat);
    let weak_mp = weak.clone();
    app.on_open_mention_profile(move |target_jid| {
        let jid = target_jid.to_string();
        let (acc, _) = cc_mp
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let Some(store_mp) = acc_mp.store(&acc) else {
            return;
        };
        let Some(app) = weak_mp.upgrade() else {
            return;
        };
        let name = chat_display_name(&store_mp, &jid);
        let phone = if jid.starts_with("tg:") {
            store_mp
                .tg_peer(&jid)
                .ok()
                .flatten()
                .and_then(|p| p.username.map(|u| format!("@{u}")).or(p.phone))
                .unwrap_or_default()
        } else {
            resolve_phone_display(&store_mp, &jid)
        };
        let (avatar, has_avatar) = avatar_image(&store_mp, &jid);
        app.set_mention_profile_account(SharedString::from(acc.as_str()));
        app.set_mention_profile_jid(SharedString::from(jid.as_str()));
        app.set_mention_profile_name(SharedString::from(name.as_str()));
        app.set_mention_profile_phone(SharedString::from(phone.as_str()));
        app.set_mention_profile_initial(SharedString::from(initial_of(&name)));
        app.set_mention_profile_color_index(avatar_color_index(&jid));
        app.set_mention_profile_avatar(avatar);
        app.set_mention_profile_has_avatar(has_avatar);
        app.set_mention_profile_open(true);
    });
    let sv_vm_mute = story_video.clone();
    let weak_vm_mute = weak.clone();
    app.on_video_modal_toggle_mute(move || {
        sv_vm_mute.toggle_mute(weak_vm_mute.clone());
    });
    let sv_vm_pause = story_video.clone();
    let weak_vm_pause = weak.clone();
    app.on_video_modal_toggle_pause(move || {
        sv_vm_pause.toggle_pause(weak_vm_pause.clone());
    });
    let sv_vm_seek = story_video.clone();
    let weak_vm_seek = weak.clone();
    app.on_video_modal_seek(move |frac| {
        sv_vm_seek.seek(weak_vm_seek.clone(), frac);
    });

    // 📄 abrir documento (ou baixar sob demanda se ainda não estiver em disco)
    let rt_doc_open = rt_handle.clone();
    let acc_doc_open = Arc::clone(&accounts);
    let notice_doc_open = notice_tx.clone();
    let cc_doc_open = Arc::clone(&current_chat);
    let weak_doc_open = weak.clone();
    app.on_open_document(move |msg_id, path| {
        let path_str = path.to_string();
        if !path_str.is_empty() && std::path::Path::new(&path_str).exists() {
            media_io::open_with_os(&path_str);
            return;
        }
        let msg_id = msg_id.to_string();
        let acc = Arc::clone(&acc_doc_open);
        let (cur_acc_open, _) = cc_doc_open
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let notice = notice_doc_open.clone();
        let cc = Arc::clone(&cc_doc_open);
        let weak = weak_doc_open.clone();
        let _ = notice.send("Baixando arquivo…".into());
        rt_doc_open.spawn(async move {
            let Some(backend) = acc.backend(&cur_acc_open) else {
                let _ = notice.send("conta da conversa indisponível".into());
                return;
            };
            let Some(store) = acc.store(&cur_acc_open) else {
                return;
            };
            match ensure_local_media_backend(&backend, &store, &msg_id, &path_str).await {
                Ok(local_path) => {
                    media_io::open_with_os(&local_path);
                    let (cur_acc, cur) = cc
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .clone();
                    let acc_ui = Arc::clone(&acc);
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(app) = weak.upgrade() {
                            if !cur.is_empty() {
                                if let (Some(st), Some(md)) =
                                    (acc_ui.store(&cur_acc), acc_ui.media_dir(&cur_acc))
                                {
                                    load_messages_into(&app, &st, &md, &cur);
                                }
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
    let acc_doc_save = Arc::clone(&accounts);
    let notice_doc_save = notice_tx.clone();
    let cc_doc_save = Arc::clone(&current_chat);
    let weak_doc_save = weak.clone();
    app.on_save_document(move |msg_id, path, suggested_name| {
        let msg_id = msg_id.to_string();
        let path_str = path.to_string();
        let suggested = suggested_name.to_string();
        let acc = Arc::clone(&acc_doc_save);
        let (cur_acc_save, _) = cc_doc_save
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let notice = notice_doc_save.clone();
        let cc = Arc::clone(&cc_doc_save);
        let weak = weak_doc_save.clone();
        rt_doc_save.spawn(async move {
            let need_download = path_str.is_empty() || !std::path::Path::new(&path_str).exists();
            if need_download {
                let _ = notice.send("Baixando arquivo…".into());
            }
            let Some(backend) = acc.backend(&cur_acc_save) else {
                let _ = notice.send("conta da conversa indisponível".into());
                return;
            };
            let Some(store) = acc.store(&cur_acc_save) else {
                return;
            };
            let local_path =
                match ensure_local_media_backend(&backend, &store, &msg_id, &path_str).await {
                    Ok(p) => p,
                    Err(e) => {
                        tracing::warn!("baixar documento {msg_id}: {e}");
                        let _ = notice.send(format!("Falha ao baixar arquivo: {e}"));
                        return;
                    }
                };
            if need_download {
                let (cur_acc, cur) = cc
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone();
                let acc_ui = Arc::clone(&acc);
                let weak_ui = weak.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(app) = weak_ui.upgrade() {
                        if !cur.is_empty() {
                            if let (Some(st), Some(md)) =
                                (acc_ui.store(&cur_acc), acc_ui.media_dir(&cur_acc))
                            {
                                load_messages_into(&app, &st, &md, &cur);
                            }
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
                Ok(Ok(None)) | Err(_) => {}
                Ok(Err(e)) => {
                    let _ = notice.send(format!("Erro ao salvar: {e}"));
                }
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
        if cc_rec
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .1
            .is_empty()
        {
            return;
        }
        let mut slot = rec_start
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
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
        let taken_r = rec_cancel
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(r) = taken_r {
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
    let acc_rs = Arc::clone(&accounts);
    let rt_rs = rt_handle.clone();
    let notice_rs = notice_tx.clone();
    app.on_voice_stop_send(move || {
        let Some(r) = rec_send
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        else {
            return;
        };
        if let Some(app) = weak_rs.upgrade() {
            app.set_recording_audio(false);
            app.set_recording_duration(SharedString::from("00:00"));
        }
        let (cur_acc, jid) = cc_rs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if jid.is_empty() {
            r.cancel();
            return;
        }
        let backend = acc_rs.backend(&cur_acc);
        let store = acc_rs.store(&cur_acc);
        let rt = rt_rs.clone();
        let notice = notice_rs.clone();
        std::thread::spawn(move || match r.stop() {
            Ok(path) => {
                let Ok(data) = std::fs::read(&path) else {
                    return;
                };
                rt.spawn(async move {
                    let Some(backend) = backend else { return };
                    match backend
                        .send_media(
                            &jid,
                            rz_hub::MediaKind::Voice,
                            &data,
                            "",
                            "audio/ogg; codecs=opus",
                            "voice.ogg",
                        )
                        .await
                    {
                        Ok(id) => {
                            tracing::info!("mensagem de voz enviada {id}");
                            let local = path.to_string_lossy().into_owned();
                            if let Some(store) = store {
                                let _ = store.message_set_media_path(&id, &local);
                            }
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

    // nova conversa por número/usuário — a conta alvo é a da aba ativa
    // (ou a padrão na visão "Todas"); telegram resolve @username pelo backend
    let weak_nc = weak.clone();
    let cc_nc = Arc::clone(&current_chat);
    let acc_nc = Arc::clone(&accounts);
    let rt_nc = rt_handle.clone();
    app.on_new_chat(move |input| {
        let input = input.trim().to_string();
        if input.len() < 3 {
            return;
        }
        let Some(app) = weak_nc.upgrade() else { return };
        let active = app.get_active_account().to_string();
        let Some(account) = acc_nc.compose_account(&active) else {
            return;
        };
        let Some(backend) = acc_nc.backend(&account) else {
            return;
        };
        let acc2 = Arc::clone(&acc_nc);
        let cc2 = Arc::clone(&cc_nc);
        let weak2 = weak_nc.clone();
        rt_nc.spawn(async move {
            // resolve_chat normaliza: número vira jid whatsapp, @user vira
            // peer telegram — cada plataforma no seu formato canônico
            let Ok(chat) = backend.resolve_chat(&input).await else {
                return;
            };
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_secs() as i64);
            let Some(store) = acc2.store(&account) else {
                return;
            };
            let _ = store.upsert_chat(&chat, None, now);
            *cc2.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) =
                (account.clone(), chat.clone());
            let md = acc2.media_dir(&account).unwrap_or_default();
            let acc3 = Arc::clone(&acc2);
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(app) = weak2.upgrade() {
                    let active_now = app.get_active_account().to_string();
                    if !active_now.is_empty() && active_now != account {
                        app.set_active_account(SharedString::from(account.as_str()));
                    }
                    let active = app.get_active_account().to_string();
                    reload_chats(&app, &acc3, &active, "");
                    load_messages_into(&app, &store, &md, &chat);
                    app.set_current_chat_account(SharedString::from(account.as_str()));
                    app.set_current_chat_via(SharedString::from(via_label(&acc3, &account)));
                    set_current_chat_header(&app, &store, &chat);
                }
            });
        });
    });

    // busca global na sidebar: conversas + contatos + mensagens de TODAS
    // as contas visíveis na aba — resultados carregam conta e plataforma
    let weak_s = weak.clone();
    let acc_s = Arc::clone(&accounts);
    app.on_search_changed(move |text| {
        let q = text.to_string();
        (*SEARCH_FILTER
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner))
        .clone_from(&q);
        if let Some(app) = weak_s.upgrade() {
            let active = app.get_active_account().to_string();
            reload_chats(&app, &acc_s, &active, &q);
            update_global_search_results(&app, &acc_s, &active, &q);
        }
    });

    // abrir conversa a partir de contato encontrado na busca ou cartão de contato recebido
    let cc_oc = Arc::clone(&current_chat);
    let weak_oc = weak.clone();
    let acc_oc = Arc::clone(&accounts);
    app.on_open_contact_chat(move |target_acc, jid_or_phone, display_name| {
        let raw = jid_or_phone.trim();
        let jid = if raw.contains('@') || raw.starts_with("tg:") {
            raw.to_string()
        } else {
            let digits: String = raw.chars().filter(char::is_ascii_digit).collect();
            if digits.len() < 6 {
                return;
            }
            format!("{digits}@s.whatsapp.net")
        };
        let Some(app) = weak_oc.upgrade() else { return };
        let active = app.get_active_account().to_string();
        let account = if !target_acc.is_empty() && acc_oc.entry(target_acc.as_str()).is_some() {
            Some(target_acc.to_string())
        } else {
            acc_oc
                .compose_account(&active)
                .filter(|a| acc_oc.wa(a).is_some())
                .or_else(|| {
                    acc_oc
                        .entries()
                        .into_iter()
                        .find(|e| e.platform == rz_hub::Platform::WhatsApp)
                        .map(|e| e.id)
                })
        };
        let Some(account) = account else { return };
        let Some(store) = acc_oc.store(&account) else {
            return;
        };
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs() as i64);
        let name_opt = (!display_name.trim().is_empty()).then(|| display_name.trim());
        let _ = store.upsert_chat(&jid, name_opt, now);
        *cc_oc
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = (account.clone(), jid.clone());
        *SEARCH_FILTER
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = String::new();
        let md = acc_oc.media_dir(&account).unwrap_or_default();
        let acc2 = Arc::clone(&acc_oc);
        app.set_active_tab(0);
        app.set_search_contacts(ModelRc::new(VecModel::from(Vec::<ContactItem>::new())));
        app.set_search_messages(ModelRc::new(VecModel::from(Vec::<SearchMsgItem>::new())));
        // a aba ativa passa a ser a da conversa — abrir contato na visão de
        // outra conta esconderia a conversa recém-aberta da lista filtrada
        let active_now = app.get_active_account().to_string();
        if !active_now.is_empty() && active_now != account {
            app.set_active_account(SharedString::from(account.as_str()));
        }
        let active = app.get_active_account().to_string();
        reload_chats(&app, &acc2, &active, "");
        load_messages_into(&app, &store, &md, &jid);
        set_current_chat_header(&app, &store, &jid);
        let cur_name = chat_display_name(&store, &jid);
        populate_profile_other_accounts(&app, &acc2, &account, &jid, &cur_name);
        app.set_current_chat_account(SharedString::from(account.as_str()));
        app.set_current_chat_via(SharedString::from(via_label(&acc2, &account)));
    });

    // abrir conversa e destacar mensagem vinda da busca global
    let acc_osm = Arc::clone(&accounts);
    let cc_osm = Arc::clone(&current_chat);
    let weak_osm = weak.clone();
    app.on_open_search_message(move |account, chat_jid, msg_id| {
        let account = account.to_string();
        let jid = chat_jid.to_string();
        let mid = msg_id.to_string();
        let Some(store) = acc_osm.store(&account) else {
            return;
        };
        let md = acc_osm.media_dir(&account).unwrap_or_default();
        *cc_osm
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = (account.clone(), jid.clone());
        if let Some(app) = weak_osm.upgrade() {
            app.set_active_tab(0);
            load_messages_into(&app, &store, &md, &jid);
            set_current_chat_header(&app, &store, &jid);
            app.set_current_chat_account(SharedString::from(account.as_str()));
            app.set_current_chat_via(SharedString::from(via_label(&acc_osm, &account)));
            // aba coerente com a conta da mensagem encontrada
            let active_now = app.get_active_account().to_string();
            if !active_now.is_empty() && active_now != account {
                app.set_active_account(SharedString::from(account.as_str()));
                let active = app.get_active_account().to_string();
                reload_chats(&app, &acc_osm, &active, "");
            }
            app.set_highlighted_msg_id(SharedString::from(mid.as_str()));
            sync_search_match_flags(&app, std::slice::from_ref(&mid));
            scroll_to_message(&app, &mid);
        }
    });

    // busca dentro da conversa ativa
    let cc_cs = Arc::clone(&current_chat);
    let acc_cs = Arc::clone(&accounts);
    let icm_cs = Arc::clone(&in_chat_matches);
    let weak_cs = weak.clone();
    app.on_chat_search_changed(move |query| {
        let q = query.trim().to_string();
        let (cur_acc, jid) = cc_cs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let Some(store_cs) = acc_cs.store(&cur_acc) else {
            return;
        };
        if jid.is_empty() || q.is_empty() {
            *icm_cs
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = (Vec::new(), 0);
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
        *icm_cs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = (ids.clone(), active_idx);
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
            let mut guard = icm_step
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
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
        *icm_cls
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = (Vec::new(), 0);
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
    let acc_sc = Arc::clone(&accounts);
    let rt_sc = rt_handle.clone();
    let notice_sc = notice_tx.clone();
    app.on_send_contact(move |name, phone| {
        let (cur_acc, jid_s) = cc_sc
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if jid_s.is_empty() {
            return;
        }
        let name = name.trim().to_string();
        let phone = phone.trim().to_string();
        if name.is_empty() {
            return;
        }
        // cartão de contato vcard é whatsapp-only — telegram tem formato próprio
        // ainda não coberto pela abstração
        let Some(client) = acc_sc.wa(&cur_acc) else {
            let _ = notice_sc.send("compartilhar contato ainda é whatsapp-only".into());
            return;
        };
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
    let acc_f = Arc::clone(&accounts);
    app.on_filter_changed(move |filter| {
        *CHAT_FILTER
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = filter;
        if let Some(app) = weak_f.upgrade() {
            let active = app.get_active_account().to_string();
            reload_chats(&app, &acc_f, &active, &ui_filter());
        }
    });

    // configurações parametrizáveis
    let store_cfg = Arc::clone(&store);
    let cfg_bool = Arc::clone(&settings);
    app.on_setting_bool_changed(move |key, val| {
        cfg_bool
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .set_bool_key(&store_cfg, key.as_str(), val);
    });

    let store_font = Arc::clone(&store);
    let cfg_font = Arc::clone(&settings);
    app.on_setting_font_size_changed(move |level| {
        cfg_font
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .set_font_size_level(&store_font, level);
    });

    let store_lang = Arc::clone(&store);
    let cfg_lang = Arc::clone(&settings);
    let tray_lang = tray_handle.clone();
    app.on_setting_language_changed(move |lang| {
        cfg_lang
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .set_language(&store_lang, lang);
        tray_lang.set_language(lang);
    });

    let store_stt_m = Arc::clone(&store);
    let cfg_stt_m = Arc::clone(&settings);
    app.on_setting_stt_mode_changed(move |mode| {
        cfg_stt_m
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .set_stt_mode(&store_stt_m, mode);
    });

    let store_stt_l = Arc::clone(&store);
    let cfg_stt_l = Arc::clone(&settings);
    app.on_setting_stt_language_changed(move |lang| {
        cfg_stt_l
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .set_stt_language(&store_stt_l, lang.as_str());
    });

    let store_stt_a = Arc::clone(&store);
    let cfg_stt_a = Arc::clone(&settings);
    let notice_stt = notice_tx.clone();
    let weak_stt_a = weak.clone();
    app.set_cfg_whisper_installed(transcribe::local_whisper_installed(&models_dir()));
    app.on_setting_stt_api_saved(move |url, key, model, lang| {
        cfg_stt_a
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .set_stt_api_config(
                &store_stt_a,
                url.as_str(),
                key.as_str(),
                model.as_str(),
                lang.as_str(),
            );
        if let Some(app) = weak_stt_a.upgrade() {
            app.set_cfg_stt_feedback(SharedString::from("Configurações de transcrição salvas!"));
        }
        let _ = notice_stt.send("toast:Configurações de transcrição salvas".to_string());
    });

    let cfg_stt_ord = Arc::clone(&settings);
    let store_stt_ord = Arc::clone(&store);
    let notice_stt_ord = notice_tx.clone();
    app.on_setting_stt_hybrid_order_changed(move |order| {
        cfg_stt_ord
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .set_stt_hybrid_order(&store_stt_ord, order.as_str());
        let _ = notice_stt_ord.send("toast:Ordem do modo híbrido atualizada".to_string());
    });

    let cfg_ai_sv = Arc::clone(&settings);
    let store_ai_sv = Arc::clone(&store);
    let notice_ai_sv = notice_tx.clone();
    let weak_ai_sv = weak.clone();
    app.on_setting_ai_saved(
        move |prov, model, img_model, or_k, gem_k, oai_k, groq_k, cust_u, cust_k| {
            let has_img = {
                let mut cfg = cfg_ai_sv
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                cfg.set_ai_config(
                    &store_ai_sv,
                    prov.as_str(),
                    model.as_str(),
                    img_model.as_str(),
                    or_k.as_str(),
                    gem_k.as_str(),
                    oai_k.as_str(),
                    groq_k.as_str(),
                    cust_u.as_str(),
                    cust_k.as_str(),
                );
                cfg.ai_config().has_image_capable_provider()
            };
            if let Some(app) = weak_ai_sv.upgrade() {
                app.set_ai_image_available(has_img);
                app.set_cfg_ai_feedback(SharedString::from(
                    "Configurações de IA salvas com sucesso!",
                ));
                app.set_cfg_ai_feedback_is_error(false);
            }
            let _ = notice_ai_sv.send("toast:Configurações de IA salvas".to_string());
        },
    );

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
                *pr_init
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(rel);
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
                    *pr.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(rel);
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
        let Some(rel) = pr_inst.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone() else {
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
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .map(|r| r.html_url.clone())
            .filter(|u| u.starts_with("https://"))
            .unwrap_or_else(|| {
                format!(
                    "https://github.com/{}/releases/latest",
                    updater::GITHUB_REPO
                )
            });
        media_io::open_with_os(&url);
    });

    let weak_dis = weak.clone();
    app.on_update_dismiss(move || {
        if let Some(app) = weak_dis.upgrade() {
            app.set_update_modal_open(false);
        }
    });

    // perfil do contato: forçar atualização da foto — backend unificado
    // (telegram baixa a foto do peer pela nuvem)
    let cc_av = Arc::clone(&current_chat);
    let acc_av = Arc::clone(&accounts);
    let rt_av = rt_handle.clone();
    let weak_av = weak.clone();
    app.on_refresh_contact_avatar(move || {
        let (cur_acc, jid) = cc_av
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if jid.is_empty() {
            return;
        }
        if let (Some(app), Some(st)) = (weak_av.upgrade(), acc_av.store(&cur_acc)) {
            let cur_name = chat_display_name(&st, &jid);
            populate_profile_other_accounts(&app, &acc_av, &cur_acc, &jid, &cur_name);
        }
        if let Some(client) = acc_av.wa(&cur_acc) {
            rt_av.spawn(async move {
                rz_client::avatar::refresh_profile_picture_bg(&client, &jid);
            });
        } else if let Some(backend) = acc_av.backend(&cur_acc) {
            rt_av.spawn(async move {
                let _ = backend.download_avatar(&jid).await;
            });
        }
    });

    // meu perfil: nome, recado e foto — wa-only, resolve a conta na hora
    let acc_mn = Arc::clone(&accounts);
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
        let Some((client, _)) = default_wa(&acc_mn) else {
            let _ = notice_mn.send("profile-feedback:recurso whatsapp — sem conta wa".into());
            return;
        };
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

    let acc_ma = Arc::clone(&accounts);
    let rt_ma = rt_handle.clone();
    let weak_ma = weak.clone();
    let notice_ma = notice_tx.clone();
    app.on_save_my_about(move |about| {
        let about = about.trim().to_string();
        if let Some(app) = weak_ma.upgrade() {
            app.set_my_profile_feedback(SharedString::from("Salvando recado…"));
        }
        let Some((client, _)) = default_wa(&acc_ma) else {
            let _ = notice_ma.send("profile-feedback:recurso whatsapp — sem conta wa".into());
            return;
        };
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

    let acc_mp = Arc::clone(&accounts);
    let rt_mp = rt_handle.clone();
    let notice_mp = notice_tx.clone();
    let md_ma = media_dir.clone();
    app.on_change_my_avatar(move || {
        let Some((client, _)) = default_wa(&acc_mp) else {
            let _ = notice_mp.send("profile-feedback:recurso whatsapp — sem conta wa".into());
            return;
        };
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

    // stories / status do whatsapp (status@broadcast) + player inline de vídeo
    let acc_st = Arc::clone(&accounts);
    let weak_stories = weak.clone();
    let rt_st = rt_handle.clone();
    let notice_st = notice_tx.clone();
    let sv_load = story_video.clone();
    app.on_stories_load(move || {
        if let Some(app) = weak_stories.upgrade() {
            reload_stories(&app, &acc_st, None, false);
            sync_story_video_playback(&app, &sv_load, &weak_stories);
            let cur = app.get_selected_story_author().to_string();
            let prio = (!cur.is_empty()).then_some(cur);
            spawn_missing_story_media(&acc_st, &rt_st, &notice_st, prio.as_deref());
        }
    });

    let acc_st2 = Arc::clone(&accounts);
    let weak_stories2 = weak.clone();
    let rt_st2 = rt_handle.clone();
    let notice_st2 = notice_tx.clone();
    let sv_sel = story_video.clone();
    app.on_story_select_author(move |author_jid| {
        if let Some(app) = weak_stories2.upgrade() {
            let author = author_jid.to_string();
            reload_stories(&app, &acc_st2, Some(author.as_str()), false);
            mark_current_story_seen(&app, &acc_st2);
            reload_stories(&app, &acc_st2, Some(author.as_str()), true);
            sync_story_video_playback(&app, &sv_sel, &weak_stories2);
            spawn_missing_story_media(&acc_st2, &rt_st2, &notice_st2, Some(author.as_str()));
        }
    });

    let acc_st_flt = Arc::clone(&accounts);
    let weak_stories_flt = weak.clone();
    let sv_flt = story_video.clone();
    app.on_story_filter_changed(move |_filter| {
        if let Some(app) = weak_stories_flt.upgrade() {
            reload_stories(&app, &acc_st_flt, None, false);
            sync_story_video_playback(&app, &sv_flt, &weak_stories_flt);
        }
    });

    let acc_st_next = Arc::clone(&accounts);
    let weak_stories_next = weak.clone();
    let rt_st_next = rt_handle.clone();
    let notice_st_next = notice_tx.clone();
    let sv_next = story_video.clone();
    app.on_story_next(move || {
        if let Some(app) = weak_stories_next.upgrade() {
            let entries = app.get_story_entries();
            let idx = app.get_story_index();
            let len = entries.row_count() as i32;
            let story_filter = app.get_story_filter();
            if idx + 1 < len {
                // No filtro "Não vistos", pula direto para o próximo story ainda não visto
                // do autor atual; se todos os restantes já foram vistos, vai para o próximo autor.
                let next_idx = if story_filter == 1 {
                    ((idx + 1)..len)
                        .find(|&i| entries.row_data(i as usize).is_some_and(|e| !e.seen))
                } else {
                    Some(idx + 1)
                };
                if let Some(ni) = next_idx {
                    app.set_story_index(ni);
                    mark_current_story_seen(&app, &acc_st_next);
                    let cur = app.get_selected_story_author().to_string();
                    let sel = (!cur.is_empty()).then_some(cur);
                    reload_stories(&app, &acc_st_next, sel.as_deref(), true);
                    sync_story_video_playback(&app, &sv_next, &weak_stories_next);
                    return;
                }
            }
            // fim dos status deste contato — avança automaticamente para o próximo
            let authors = app.get_story_authors();
            let cur_author = app.get_selected_story_author().to_string();
            let mut next_author: Option<String> = None;
            let count = authors.row_count();
            let mut found_cur = false;
            for i in 0..count {
                if let Some(a) = authors.row_data(i) {
                    if a.jid.as_str() == cur_author.as_str() {
                        found_cur = true;
                        if let Some(nxt) = authors.row_data(i + 1) {
                            next_author = Some(nxt.jid.to_string());
                        }
                        break;
                    }
                }
            }
            // No filtro "Não vistos" (story_filter == 1), o autor atual já pode ter sido
            // removido de `authors` assim que seu último story foi marcado como visto:
            // nesse caso, o próximo não visto da lista é o primeiro restante (ou o próximo
            // na ordem de recência).
            if next_author.is_none()
                && ((story_filter == 1 && !found_cur)
                    || cur_author == app.get_my_story_jid().as_str())
            {
                if let Some(first) = authors.row_data(0) {
                    if first.jid.as_str() != cur_author.as_str() {
                        next_author = Some(first.jid.to_string());
                    }
                }
            }
            if let Some(next_jid) = next_author {
                reload_stories(&app, &acc_st_next, Some(next_jid.as_str()), false);
                mark_current_story_seen(&app, &acc_st_next);
                reload_stories(&app, &acc_st_next, Some(next_jid.as_str()), true);
                sync_story_video_playback(&app, &sv_next, &weak_stories_next);
                spawn_missing_story_media(
                    &acc_st_next,
                    &rt_st_next,
                    &notice_st_next,
                    Some(next_jid.as_str()),
                );
            }
        }
    });

    let acc_st_prev = Arc::clone(&accounts);
    let weak_stories_prev = weak.clone();
    let rt_st_prev = rt_handle.clone();
    let notice_st_prev = notice_tx.clone();
    let sv_prev = story_video.clone();
    app.on_story_prev(move || {
        if let Some(app) = weak_stories_prev.upgrade() {
            let idx = app.get_story_index();
            if idx > 0 {
                app.set_story_index(idx - 1);
                sync_story_video_playback(&app, &sv_prev, &weak_stories_prev);
                return;
            }
            let authors = app.get_story_authors();
            let cur_author = app.get_selected_story_author().to_string();
            let count = authors.row_count();
            for i in 1..count {
                if let Some(a) = authors.row_data(i) {
                    if a.jid.as_str() == cur_author.as_str() {
                        if let Some(prev) = authors.row_data(i - 1) {
                            let prev_jid = prev.jid.to_string();
                            reload_stories(&app, &acc_st_prev, Some(prev_jid.as_str()), false);
                            mark_current_story_seen(&app, &acc_st_prev);
                            reload_stories(&app, &acc_st_prev, Some(prev_jid.as_str()), true);
                            sync_story_video_playback(&app, &sv_prev, &weak_stories_prev);
                            spawn_missing_story_media(
                                &acc_st_prev,
                                &rt_st_prev,
                                &notice_st_prev,
                                Some(prev_jid.as_str()),
                            );
                        }
                        break;
                    }
                }
            }
        }
    });

    let sv_mute = story_video.clone();
    let weak_sv_mute = weak.clone();
    app.on_story_video_toggle_mute(move || {
        sv_mute.toggle_mute(weak_sv_mute.clone());
    });

    let sv_pause = story_video.clone();
    let weak_sv_pause = weak.clone();
    app.on_story_video_toggle_pause(move || {
        sv_pause.toggle_pause(weak_sv_pause.clone());
    });

    let sv_seek = story_video.clone();
    let weak_sv_seek = weak.clone();
    app.on_story_video_seek(move |frac| {
        sv_seek.seek(weak_sv_seek.clone(), frac);
    });

    let sv_stop = story_video.clone();
    let weak_sv_stop = weak.clone();
    app.on_story_video_stop(move || {
        sv_stop.stop(Some(&weak_sv_stop));
    });

    // Infinite-scroll da lista de conversas
    let acc_more = Arc::clone(&accounts);
    let weak_more = weak.clone();
    app.on_load_more_chats(move || {
        CHAT_PAGE_LIMIT.fetch_add(80, std::sync::atomic::Ordering::Relaxed);
        if let Some(app) = weak_more.upgrade() {
            let active = app.get_active_account().to_string();
            reload_chats(&app, &acc_more, &active, &ui_filter());
        }
    });

    // Paginação + backfill sob demanda de mensagens antigas da conversa ativa
    let acc_older = Arc::clone(&accounts);
    let cc_older = Arc::clone(&current_chat);
    let weak_older = weak.clone();
    let rt_older = rt_handle.clone();
    let notice_older = notice_tx.clone();
    let md_older = media_dir.clone();
    app.on_load_older_messages(move || {
        let (cur_acc, cur_jid) = cc_older
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if cur_jid.is_empty() {
            return;
        }
        let Some(store) = acc_older.store(&cur_acc) else {
            return;
        };
        let cur_limit = MSG_PAGE_LIMIT
            .load(std::sync::atomic::Ordering::Relaxed)
            .max(80);
        let probe = store
            .messages_for_chat(&cur_jid, (cur_limit + 1) as u32, None)
            .unwrap_or_default();
        if probe.len() > cur_limit {
            MSG_PAGE_LIMIT.store(cur_limit + 80, std::sync::atomic::Ordering::Relaxed);
            let md = acc_older
                .media_dir(&cur_acc)
                .unwrap_or_else(|| md_older.clone());
            if let Some(app) = weak_older.upgrade() {
                load_messages_into(&app, &store, &md, &cur_jid);
            }
            return;
        }
        // já chegou na mensagem mais antiga local — dispara backfill remoto
        let Some(oldest) = probe.last().cloned() else {
            return;
        };
        if let Some(app) = weak_older.upgrade() {
            app.set_chat_loading_older(true);
        }
        let acc = Arc::clone(&acc_older);
        let notice = notice_older.clone();
        rt_older.spawn(async move {
            if let Some(wa) = acc.wa(&cur_acc) {
                let _ = rz_client::history::request_history_on_demand(
                    &wa,
                    &cur_jid,
                    &oldest.msg_id,
                    oldest.from_me,
                    oldest.ts,
                    50,
                )
                .await;
                MSG_PAGE_LIMIT.fetch_add(80, std::sync::atomic::Ordering::Relaxed);
                let _ = notice.send("older-loaded".to_string());
            } else if let Some(rz_hub::AccountBackend::Telegram(tg)) = acc.backend(&cur_acc) {
                let offset_id = oldest.msg_id.parse::<i32>().unwrap_or(0);
                let _ = tg.backfill(&cur_jid, 50, offset_id).await;
                MSG_PAGE_LIMIT.fetch_add(80, std::sync::atomic::Ordering::Relaxed);
                let _ = notice.send("older-loaded".to_string());
            } else {
                let _ = notice.send("older-loaded".to_string());
            }
        });
    });

    // Perfil editável por conta conectada (dentro de Configurações → Contas)
    let acc_pn = Arc::clone(&accounts);
    let rt_pn = rt_handle.clone();
    let notice_pn = notice_tx.clone();
    app.on_account_save_profile_name(move |acc_id, name| {
        let acc_id = acc_id.to_string();
        let name = name.trim().to_string();
        if name.is_empty() {
            return;
        }
        let Some(client) = acc_pn.wa(&acc_id) else {
            let _ = notice_pn.send("perfil editável apenas para contas WhatsApp".into());
            return;
        };
        let notice = notice_pn.clone();
        rt_pn.spawn(async move {
            match rz_client::avatar::update_pushname(&client, &name).await {
                Ok(()) => {
                    let _ = notice.send("reload-accounts".to_string());
                    let _ = notice.send("Nome de exibição atualizado!".to_string());
                }
                Err(e) => {
                    let _ = notice.send(format!("Erro ao salvar nome: {e}"));
                }
            }
        });
    });

    let acc_pa = Arc::clone(&accounts);
    let rt_pa = rt_handle.clone();
    let notice_pa = notice_tx.clone();
    app.on_account_save_profile_about(move |acc_id, about| {
        let acc_id = acc_id.to_string();
        let about = about.trim().to_string();
        let Some(client) = acc_pa.wa(&acc_id) else {
            let _ = notice_pa.send("perfil editável apenas para contas WhatsApp".into());
            return;
        };
        let notice = notice_pa.clone();
        rt_pa.spawn(async move {
            match rz_client::avatar::set_profile_status(&client, &about).await {
                Ok(()) => {
                    let _ = notice.send("reload-accounts".to_string());
                    let _ = notice.send("Recado atualizado!".to_string());
                }
                Err(e) => {
                    let _ = notice.send(format!("Erro ao salvar recado: {e}"));
                }
            }
        });
    });

    let acc_pav = Arc::clone(&accounts);
    let rt_pav = rt_handle.clone();
    let notice_pav = notice_tx.clone();
    let md_pav = media_dir.clone();
    app.on_account_change_avatar(move |acc_id| {
        let acc_id = acc_id.to_string();
        let Some(client) = acc_pav.wa(&acc_id) else {
            let _ = notice_pav.send("foto editável apenas para contas WhatsApp".into());
            return;
        };
        let md = acc_pav.media_dir(&acc_id).unwrap_or_else(|| md_pav.clone());
        let rt = rt_pav.clone();
        let notice = notice_pav.clone();
        std::thread::spawn(move || {
            let Some(path) = rfd::FileDialog::new()
                .set_title("Escolher foto de perfil")
                .add_filter("Imagens", &["jpg", "jpeg", "png", "webp"])
                .pick_file()
            else {
                return;
            };
            match media_io::image_to_avatar_jpeg(&md, &path) {
                Ok(jpeg) => {
                    rt.spawn(async move {
                        match rz_client::avatar::set_profile_picture(&client, &jpeg).await {
                            Ok(_) => {
                                let _ = notice.send("reload-accounts".to_string());
                                let _ = notice.send("Foto de perfil atualizada!".to_string());
                            }
                            Err(e) => {
                                let _ = notice.send(format!("Erro ao atualizar foto: {e}"));
                            }
                        }
                    });
                }
                Err(e) => {
                    let _ = notice.send(format!("Erro ao processar imagem: {e}"));
                }
            }
        });
    });

    let acc_pts = Arc::clone(&accounts);
    let rt_pts = rt_handle.clone();
    let notice_pts = notice_tx.clone();
    app.on_post_text_status(move |text| {
        let text = text.to_string();
        let Some((client, _)) = default_wa(&acc_pts) else {
            let _ = notice_pts.send("erro status: recurso whatsapp — sem conta wa".into());
            return;
        };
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

    let acc_pis = Arc::clone(&accounts);
    let rt_pis = rt_handle.clone();
    let notice_pis = notice_tx.clone();
    app.on_post_image_status(move || {
        let Some((client, _)) = default_wa(&acc_pis) else {
            let _ = notice_pis.send("erro imagem status: recurso whatsapp — sem conta wa".into());
            return;
        };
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
    let acc_unp = Arc::clone(&accounts);
    let weak_unp = weak.clone();
    app.on_unpin_message(move || {
        let (cur_acc, chat) = cc_unp
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if !chat.is_empty() {
            if let Some(store_unp) = acc_unp.store(&cur_acc) {
                let _ = store_unp.kv_delete(&format!("pin:{chat}"));
            }
        }
        if let Some(app) = weak_unp.upgrade() {
            app.set_pinned_msg_id(SharedString::from(""));
            app.set_pinned_text(SharedString::from(""));
        }
    });

    // encaminhar mensagens selecionadas: o destino chega como "conta|jid"
    // e o hub cuida do cross-account — texto vai como texto, mídia é
    // baixada na conta de origem e reenviada pela de destino, mesmo
    // entre whatsapp e telegram
    let fs_send = Arc::clone(&forward_selected);
    let hub_fw = Arc::clone(&hub);
    let acc_fw = Arc::clone(&accounts);
    let rt_fw = rt_handle.clone();
    let weak_fw = weak.clone();
    let notice_fw = notice_tx.clone();
    let cc_fw = Arc::clone(&current_chat);
    app.on_forward_to_chat(move |target_key| {
        let ids = fs_send
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if ids.is_empty() {
            return;
        }
        let target_str = target_key.to_string();
        let mut parts = target_str.splitn(2, '|');
        let (to_account, to_chat) = match (parts.next(), parts.next()) {
            (Some(a), Some(j)) if !j.is_empty() => (a.to_string(), j.to_string()),
            _ => {
                // formato legado sem conta: usa a conta da conversa aberta
                let (cur_acc, _) = cc_fw
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone();
                (cur_acc, target_str.clone())
            }
        };
        let (cur_acc, _) = cc_fw
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let from_account = cur_acc;
        let Some(store_src) = acc_fw.store(&from_account) else {
            return;
        };
        let mut msgs: Vec<rz_store::StoredMessage> = ids
            .iter()
            .filter_map(|id| store_src.message_by_id(id).ok().flatten())
            .collect();
        if msgs.is_empty() {
            return;
        }
        msgs.sort_by_key(|m| m.ts);
        let sorted_ids: Vec<String> = msgs.iter().map(|m| m.msg_id.clone()).collect();
        let target_name = acc_fw
            .store(&to_account)
            .map_or_else(|| to_chat.clone(), |st| chat_display_name(&st, &to_chat));
        let total = msgs.len();
        if let Some(app) = weak_fw.upgrade() {
            app.set_forward_status(SharedString::from(format!(
                "Encaminhando {} para {target_name}…",
                if total == 1 {
                    "1 mensagem".to_string()
                } else {
                    format!("{total} mensagens")
                }
            )));
        }
        let hub2 = Arc::clone(&hub_fw);
        let notice = notice_fw.clone();
        rt_fw.spawn(async move {
            let outcomes = hub2
                .forward(&from_account, &sorted_ids, &to_account, &to_chat)
                .await
                .unwrap_or_default();
            let sent = outcomes.iter().filter(|o| o.error.is_none()).count();
            let last_err = outcomes
                .iter()
                .find_map(|o| o.error.clone())
                .unwrap_or_default();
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
                    "forward-ok:{sent}/{total} encaminhadas para {target_name} (erro: {last_err})",
                ));
                let _ = notice.send("reload-chat".to_string());
            } else {
                let _ = notice.send(format!(
                    "forward-ok:Erro ao encaminhar: {}",
                    if last_err.is_empty() {
                        "falha desconhecida".to_string()
                    } else {
                        last_err
                    }
                ));
            }
        });
    });

    // editar nome do grupo — group_set_title é unificado (wa e telegram)
    let cc_rg = Arc::clone(&current_chat);
    let acc_rg = Arc::clone(&accounts);
    let rt_rg = rt_handle.clone();
    let weak_rg = weak.clone();
    let notice_rg = notice_tx.clone();
    app.on_rename_group(move |new_name| {
        let (cur_acc, jid_s) = cc_rg
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let trimmed = new_name.trim().to_string();
        if jid_s.is_empty() || trimmed.is_empty() {
            return;
        }
        if let Some(app) = weak_rg.upgrade() {
            app.set_group_feedback(SharedString::from("Atualizando nome do grupo…"));
        }
        let backend = acc_rg.backend(&cur_acc);
        let notice = notice_rg.clone();
        rt_rg.spawn(async move {
            if let Some(backend) = backend {
                match backend.group_set_title(&jid_s, &trimmed).await {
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

    // anexo tipado: imagem / áudio / vídeo / documento — send_media unificado
    // cobre as duas plataformas; o mime orienta a renderização inline no destino
    let cc3 = Arc::clone(&current_chat);
    let acc_attach = Arc::clone(&accounts);
    let rt_attach = rt_handle.clone();
    let notice_attach = notice_tx.clone();
    app.on_attach_typed(move |kind| {
        let (cur_acc, jid) = cc3
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if jid.is_empty() {
            return;
        }
        let kind = kind.to_string();
        let backend = acc_attach.backend(&cur_acc);
        let store = acc_attach.store(&cur_acc);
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
                .map_or_else(|| "arquivo".into(), |f| f.to_string_lossy().into_owned());
            let ext = path
                .extension()
                .map(|e| e.to_string_lossy().to_lowercase())
                .unwrap_or_default();
            rt.spawn(async move {
                let Some(backend) = backend else { return };
                let (mk, mime) = match kind.as_str() {
                    "image" => {
                        let mime = if ext == "png" {
                            "image/png"
                        } else if ext == "webp" {
                            "image/webp"
                        } else {
                            "image/jpeg"
                        };
                        (rz_hub::MediaKind::Image, mime.to_string())
                    }
                    "audio" => {
                        let mime = match ext.as_str() {
                            "mp3" => "audio/mpeg",
                            "m4a" | "aac" => "audio/mp4",
                            "wav" => "audio/wav",
                            _ => "audio/ogg; codecs=opus",
                        };
                        (rz_hub::MediaKind::Audio, mime.to_string())
                    }
                    "video" => (rz_hub::MediaKind::Video, "video/mp4".to_string()),
                    _ => {
                        let mime = mime_guess::from_path(&path)
                            .first_raw()
                            .unwrap_or("application/octet-stream")
                            .to_string();
                        (rz_hub::MediaKind::Document, mime)
                    }
                };
                match backend
                    .send_media(&jid, mk, &data, "", &mime, &filename)
                    .await
                {
                    Ok(id) => {
                        tracing::info!("mídia enviada {id}");
                        let local = path.to_string_lossy().into_owned();
                        if let Some(store) = store {
                            let _ = store.message_set_media_path(&id, &local);
                        }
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
            let taken_old = cam
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take();
            if let Some(old) = taken_old {
                old.stop();
            }
            match media_io::CameraStream::start(&md_co_inner) {
                Ok(stream) => {
                    *cam.lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(stream);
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
        let taken = cam_snap
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        let Some(stream) = taken else {
            return;
        };
        let res = stream.snapshot_to_jpeg();
        stream.stop();
        match res {
            Ok(path) => {
                let taken_old = pp_snap
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .replace(path.clone());
                if let Some(old) = taken_old {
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
        let taken_old = pp_retake
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(old) = taken_old {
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
            let taken_old = cam
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take();
            if let Some(old) = taken_old {
                old.stop();
            }
            match media_io::CameraStream::start(&md_rt_inner) {
                Ok(stream) => {
                    *cam.lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(stream);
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
        let taken_stream = cam_cancel
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(stream) = taken_stream {
            std::thread::spawn(move || stream.stop());
        }
        let taken_p = pp_cancel
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(p) = taken_p {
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
    let acc_cam = Arc::clone(&accounts);
    let rt_cam = rt_handle.clone();
    let notice_cam = notice_tx.clone();
    app.on_camera_send(move || {
        let taken_stream = cam_send
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(stream) = taken_stream {
            std::thread::spawn(move || stream.stop());
        }
        let Some(path) = pp_send
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        else {
            return;
        };
        if let Some(app) = weak_cs.upgrade() {
            app.set_camera_preview_open(false);
            app.set_camera_captured(false);
            app.set_camera_has_frame(false);
        }
        let (cur_acc, jid) = cc_cam
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if jid.is_empty() {
            let _ = std::fs::remove_file(path);
            return;
        }
        let backend = acc_cam.backend(&cur_acc);
        let store = acc_cam.store(&cur_acc);
        let notice = notice_cam.clone();
        rt_cam.spawn(async move {
            let Ok(data) = std::fs::read(&path) else {
                return;
            };
            let Some(backend) = backend else { return };
            match backend
                .send_media(
                    &jid,
                    rz_hub::MediaKind::Image,
                    &data,
                    "",
                    "image/jpeg",
                    "camera.jpg",
                )
                .await
            {
                Ok(id) => {
                    tracing::info!("foto da câmera enviada {id}");
                    let local = path.to_string_lossy().into_owned();
                    if let Some(store) = store {
                        let _ = store.message_set_media_path(&id, &local);
                    }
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
        let (_, jid) = cc_paste.lock().map(|g| g.clone()).unwrap_or_default();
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
    let acc_ps = Arc::clone(&accounts);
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
        let (cur_acc, jid) = cc_ps.lock().map(|g| g.clone()).unwrap_or_default();
        if jid.is_empty() {
            let _ = std::fs::remove_file(pasted.path);
            return;
        }
        let caption_trimmed = caption.trim().to_string();
        let backend = acc_ps.backend(&cur_acc);
        let store = acc_ps.store(&cur_acc);
        let notice = notice_ps.clone();
        rt_ps.spawn(async move {
            let Ok(data) = std::fs::read(&pasted.path) else {
                let _ = notice.send("falha ao ler imagem colada".to_string());
                return;
            };
            let Some(backend) = backend else { return };
            match backend
                .send_media(
                    &jid,
                    rz_hub::MediaKind::Image,
                    &data,
                    &caption_trimmed,
                    &pasted.mime,
                    "colada.png",
                )
                .await
            {
                Ok(id) => {
                    tracing::info!("imagem colada enviada {id}");
                    let local = pasted.path.to_string_lossy().into_owned();
                    if let Some(store) = store {
                        let _ = store.message_set_media_path(&id, &local);
                    }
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
    let pending_gifs: PendingGifs = Arc::new(std::sync::Mutex::new(None));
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
            *pg.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(res);
            let _ = notice.send("gif-results".to_string());
        });
    });

    let cc_gif = Arc::clone(&current_chat);
    let acc_gif = Arc::clone(&accounts);
    let rt_gif = rt_handle.clone();
    let notice_gif = notice_tx.clone();
    app.on_gif_send(move |mp4_url| {
        let (cur_acc, jid) = cc_gif
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if jid.is_empty() {
            return;
        }
        let url = mp4_url.to_string();
        let backend = acc_gif.backend(&cur_acc);
        let store = acc_gif.store(&cur_acc);
        let md = acc_gif.media_dir(&cur_acc);
        let notice = notice_gif.clone();
        rt_gif.spawn(async move {
            let Some(backend) = backend else { return };
            match media_io::download_gif_mp4(&url).await {
                Ok(bytes) => {
                    match backend
                        .send_media(
                            &jid,
                            rz_hub::MediaKind::Gif,
                            &bytes,
                            "",
                            "video/mp4",
                            "gif.mp4",
                        )
                        .await
                    {
                        Ok(id) => {
                            tracing::info!("GIF enviado {id}");
                            if let (Some(store), Some(md)) = (store, md) {
                                let local = md.join(format!("{id}.mp4"));
                                let _ = std::fs::create_dir_all(&md);
                                let _ = std::fs::write(&local, &bytes);
                                let _ = store.message_set_media_path(&id, &local.to_string_lossy());
                            }
                            let _ = notice.send("reload-chat".to_string());
                        }
                        Err(e) => {
                            tracing::warn!("falha ao enviar GIF: {e}");
                            let _ = notice.send(format!("falha ao enviar GIF: {e}"));
                        }
                    }
                }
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
    let acc_st = Arc::clone(&accounts);
    let rt_st = rt_handle.clone();
    let notice_st = notice_tx.clone();
    let md_ss = media_dir.clone();
    app.on_sticker_send(move |path| {
        let (cur_acc, jid) = cc_st
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if jid.is_empty() {
            return;
        }
        let path = PathBuf::from(path.as_str());
        let backend = acc_st.backend(&cur_acc);
        let store = acc_st.store(&cur_acc);
        let rt = rt_st.clone();
        let notice = notice_st.clone();
        let md_ss_inner = md_ss.clone();
        std::thread::spawn(
            move || match media_io::image_to_webp_sticker(&md_ss_inner, &path) {
                Ok(webp) => {
                    rt.spawn(async move {
                        let Some(backend) = backend else { return };
                        match backend
                            .send_media(
                                &jid,
                                rz_hub::MediaKind::Sticker,
                                &webp,
                                "",
                                "image/webp",
                                "sticker.webp",
                            )
                            .await
                        {
                            Ok(id) => {
                                tracing::info!("figurinha enviada {id}");
                                if let Some(store) = store {
                                    let _ =
                                        store.message_set_media_path(&id, &path.to_string_lossy());
                                }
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
    let acc_st2 = Arc::clone(&accounts);
    let rt_st2 = rt_handle.clone();
    let notice_st2 = notice_tx.clone();
    let md_sp = media_dir;
    app.on_sticker_pick_new(move || {
        let (cur_acc, jid) = cc_st2
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if jid.is_empty() {
            return;
        }
        let backend = acc_st2.backend(&cur_acc);
        let store = acc_st2.store(&cur_acc);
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
                        let Some(backend) = backend else { return };
                        match backend
                            .send_media(
                                &jid,
                                rz_hub::MediaKind::Sticker,
                                &webp,
                                "",
                                "image/webp",
                                "sticker.webp",
                            )
                            .await
                        {
                            Ok(id) => {
                                tracing::info!("nova figurinha enviada {id}");
                                let local = path.to_string_lossy().into_owned();
                                if let Some(store) = store {
                                    let _ = store.message_set_media_path(&id, &local);
                                }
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

    // ---------- multi-conta: abas da sidebar e modal "+ Nova Conta" ----------

    // troca de aba: fecha a conversa aberta (ela pertence a outra conta) e
    // filtra a lista — "" é a visão "Todas" agregada
    let weak_tab = weak.clone();
    let acc_tab = Arc::clone(&accounts);
    let cc_tab = Arc::clone(&current_chat);
    app.on_account_tab_selected(move |account| {
        let account = account.to_string();
        if let Some(app) = weak_tab.upgrade() {
            app.set_active_account(SharedString::from(account.as_str()));
            // a conversa aberta some ao trocar de conta — reabrir é um clique.
            // na visão "Todas" ela continua válida porque a lista a mostra
            if !account.is_empty() {
                let (cur_acc, _) = cc_tab
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone();
                if cur_acc != account {
                    *cc_tab
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) =
                        (String::new(), String::new());
                    app.set_current_chat_name(SharedString::from(""));
                    app.set_current_chat_jid(SharedString::from(""));
                    app.set_current_chat_account(SharedString::from(""));
                    app.set_current_chat_via(SharedString::from(""));
                    app.set_messages(ModelRc::new(VecModel::from(Vec::<MessageItem>::new())));
                }
            }
            reload_chats(&app, &acc_tab, &account, &ui_filter());
        }
    });

    // criar conta nova: registra no hub, conecta em background e dirige o
    // modal pelo estado — whatsapp cai direto no QR; telegram escolhe o fluxo
    let weak_add = weak.clone();
    let acc_add = Arc::clone(&accounts);
    let bridged_add = Arc::clone(&bridged);
    let ev_tx_add = ev_tx.clone();
    let rt_add = rt_handle.clone();
    let pending_add_cb = Arc::clone(&pending_add);
    app.on_add_account(move |platform| {
        let _ = start_account_auth(
            platform.as_ref(),
            &acc_add,
            &bridged_add,
            &ev_tx_add,
            &pending_add_cb,
            &weak_add,
            &rt_add,
        );
    });

    // fechar o modal desiste da conta pendente de auth — a conta continua
    // registrada e tentando sozinha; o usuário pode terminar o login depois
    let pending_close = Arc::clone(&pending_add);
    let weak_close = weak.clone();
    app.on_add_account_close(move || {
        *pending_close
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        if let Some(app) = weak_close.upgrade() {
            app.set_add_account_open(false);
            app.set_add_state(SharedString::from("pick"));
            app.set_add_status(SharedString::from(""));
            app.set_add_has_qr(false);
        }
    });

    // onboarding de primeiro uso: idioma aplica ao vivo e já persiste na
    // conta vestigial — se ela for substituída (escolha telegram) o idioma é
    // copiado para a store da conta nova no momento da criação
    let weak_onb_lang = weak.clone();
    let cfg_onb_lang = Arc::clone(&settings);
    let store_onb_lang = Arc::clone(&store);
    let tray_onb_lang = tray_handle.clone();
    app.on_onboarding_lang_selected(move |lang| {
        if let Some(app) = weak_onb_lang.upgrade() {
            app.global::<I18n>().set_lang(lang);
            app.set_cfg_language(lang);
        }
        cfg_onb_lang
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .set_language(&store_onb_lang, lang);
        tray_onb_lang.set_language(lang);
    });

    // escolha da plataforma no onboarding: whatsapp conecta a conta vestigial
    // e cai no QR em tela cheia pelo fluxo normal; telegram cria a conta real,
    // abre o modal de auth guiado e remove a vestigial do registro (nunca
    // conectou — não há sessão nem dados a preservar)
    let weak_onb = weak.clone();
    let acc_onb = Arc::clone(&accounts);
    let hub_onb = Arc::clone(&hub);
    let bridged_onb = Arc::clone(&bridged);
    let ev_tx_onb = ev_tx.clone();
    let rt_onb = rt_handle.clone();
    let pending_onb = Arc::clone(&pending_add);
    let cfg_onb = Arc::clone(&settings);
    app.on_onboarding_platform(move |platform| {
        let platform_str = platform.to_string();
        if let Some(app) = weak_onb.upgrade() {
            app.set_onboarding_open(false);
        }
        if platform_str == "telegram" {
            let lang = cfg_onb
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .language;
            let created = start_account_auth(
                &platform_str,
                &acc_onb,
                &bridged_onb,
                &ev_tx_onb,
                &pending_onb,
                &weak_onb,
                &rt_onb,
            );
            // a conta telegram nova vira a padrão antes de remover a vestigial
            // e herda o idioma escolhido — a store capturada no arranque morre
            // com a vestigial, então configurações alteradas só nesta primeira
            // sessão não persistem (voltam ao padrão no próximo arranque)
            if let Some(tg_id) = created {
                if let Some(tg_store) = acc_onb.store(&tg_id) {
                    cfg_onb
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .set_language(&tg_store, lang);
                }
                if let Err(e) = hub_onb.set_default_account(&tg_id) {
                    tracing::warn!("conta padrão telegram {tg_id}: {e}");
                }
                if let Some(vid) = &vestige_id {
                    let hub_rm = Arc::clone(&hub_onb);
                    let vid = vid.clone();
                    rt_onb.spawn(async move {
                        if let Err(e) = hub_rm.remove_account(&vid).await {
                            tracing::warn!("remover conta vestigial {vid}: {e}");
                        }
                    });
                }
            }
            if let Some(app) = weak_onb.upgrade() {
                app.set_add_account_open(true);
            }
        } else {
            // whatsapp: a vestigial é a conta real — conecta e o QR chega em
            // tela cheia pelo roteamento normal de eventos. a tela abre já no
            // "gerando QR" em vez de piscar o shell até o primeiro código chegar
            if let Some(app) = weak_onb.upgrade() {
                app.set_needs_pairing(true);
            }
            let hub_c = Arc::clone(&hub_onb);
            rt_onb.spawn(async move {
                hub_c.connect_all().await;
            });
        }
    });

    // desistir do pareamento em tela cheia: volta para a escolha de plataforma
    // do onboarding — a conta whatsapp continua tentando ao fundo, mas o QR
    // não rouba a tela enquanto o onboarding estiver aberto
    let weak_pb = weak.clone();
    app.on_pairing_back(move || {
        if let Some(app) = weak_pb.upgrade() {
            app.set_needs_pairing(false);
            app.set_onboarding_step(SharedString::from("platform"));
            app.set_onboarding_open(true);
        }
    });

    // auth telegram dirigida pelo modal — cada passo alimenta o backend e o
    // estado seguinte chega por evento (StateChanged/Authorized) ou erro direto
    let acc_ph = Arc::clone(&accounts);
    let pending_ph = Arc::clone(&pending_add);
    let rt_ph = rt_handle.clone();
    let weak_ph = weak.clone();
    app.on_add_auth_phone(move |phone| {
        let Some((account, _)) = pending_ph
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
        else {
            return;
        };
        let Some(backend) = acc_ph.backend(&account) else {
            return;
        };
        let phone = phone.trim().to_string();
        let weak2 = weak_ph.clone();
        rt_ph.spawn(async move {
            match backend.tg_auth_phone(&phone).await {
                Ok(()) => {
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(app) = weak2.upgrade() {
                            app.set_add_state(SharedString::from("tg-code"));
                            app.set_add_status(SharedString::from(""));
                        }
                    });
                }
                Err(e) => {
                    let msg = format!("erro ao enviar código: {e}");
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(app) = weak2.upgrade() {
                            app.set_add_status(SharedString::from(msg));
                        }
                    });
                }
            }
        });
    });

    let acc_cd = Arc::clone(&accounts);
    let pending_cd = Arc::clone(&pending_add);
    let rt_cd = rt_handle.clone();
    let weak_cd = weak.clone();
    app.on_add_auth_code(move |code| {
        let Some((account, _)) = pending_cd
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
        else {
            return;
        };
        let Some(backend) = acc_cd.backend(&account) else {
            return;
        };
        let code = code.trim().to_string();
        let weak2 = weak_cd.clone();
        rt_cd.spawn(async move {
            match backend.tg_auth_code(&code).await {
                Ok(rz_telegram::AuthOutcome::Done) => {
                    // o evento Authorized fecha o modal — nada a fazer aqui
                }
                Ok(rz_telegram::AuthOutcome::NeedPassword { hint }) => {
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(app) = weak2.upgrade() {
                            app.set_add_state(SharedString::from("tg-password"));
                            app.set_add_password_hint(SharedString::from(format!("dica: {hint}")));
                            app.set_add_status(SharedString::from(""));
                        }
                    });
                }
                Ok(rz_telegram::AuthOutcome::NeedCode) => {
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(app) = weak2.upgrade() {
                            app.set_add_status(SharedString::from(
                                "código incorreto — tente de novo",
                            ));
                        }
                    });
                }
                Err(e) => {
                    let msg = format!("erro no código: {e}");
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(app) = weak2.upgrade() {
                            app.set_add_status(SharedString::from(msg));
                        }
                    });
                }
            }
        });
    });

    let acc_pw = Arc::clone(&accounts);
    let pending_pw = Arc::clone(&pending_add);
    let rt_pw = rt_handle.clone();
    let weak_pw = weak.clone();
    app.on_add_auth_password(move |password| {
        let Some((account, _)) = pending_pw
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
        else {
            return;
        };
        let Some(backend) = acc_pw.backend(&account) else {
            return;
        };
        let password = password.to_string();
        let weak2 = weak_pw.clone();
        rt_pw.spawn(async move {
            if let Err(e) = backend.tg_auth_password(&password).await {
                let msg = format!("senha incorreta ou erro: {e}");
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(app) = weak2.upgrade() {
                        app.set_add_status(SharedString::from(msg));
                    }
                });
            }
            // sucesso chega pelo evento Authorized → finish_add_modal
        });
    });

    let acc_bt = Arc::clone(&accounts);
    let pending_bt = Arc::clone(&pending_add);
    let rt_bt = rt_handle.clone();
    let weak_bt = weak.clone();
    app.on_add_auth_bot(move |token| {
        let Some((account, _)) = pending_bt
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
        else {
            return;
        };
        let Some(backend) = acc_bt.backend(&account) else {
            return;
        };
        let token = token.trim().to_string();
        let weak2 = weak_bt.clone();
        rt_bt.spawn(async move {
            if let Err(e) = backend.tg_auth_bot(&token).await {
                let msg = format!("token inválido ou erro: {e}");
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(app) = weak2.upgrade() {
                        app.set_add_status(SharedString::from(msg));
                    }
                });
            }
        });
    });

    let acc_qr = Arc::clone(&accounts);
    let pending_qr = Arc::clone(&pending_add);
    let rt_qr = rt_handle.clone();
    let weak_qr = weak.clone();
    app.on_add_auth_qr(move || {
        let Some((account, _)) = pending_qr
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
        else {
            return;
        };
        let Some(backend) = acc_qr.backend(&account) else {
            return;
        };
        let weak2 = weak_qr.clone();
        rt_qr.spawn(async move {
            match backend.tg_auth_qr().await {
                Ok(url) => {
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(app) = weak2.upgrade() {
                            if !url.is_empty() {
                                if let Some(img) = qr_image(&url) {
                                    app.set_add_qr_image(img);
                                    app.set_add_has_qr(true);
                                }
                            }
                            app.set_add_status(SharedString::from(""));
                            app.set_add_state(SharedString::from("qr"));
                        }
                    });
                }
                Err(e) => {
                    let msg = format!("erro ao iniciar QR: {e}");
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(app) = weak2.upgrade() {
                            app.set_add_status(SharedString::from(msg));
                        }
                    });
                }
            }
        });
    });

    // gestão de contas nas configurações: padrão, conexão, remoção e
    // renomear — cada ação reflete nas abas e na lista na hora
    let hub_sd = Arc::clone(&hub);
    let acc_sd = Arc::clone(&accounts);
    let weak_sd = weak.clone();
    app.on_account_set_default(move |id| {
        if let Err(e) = hub_sd.set_default_account(&id) {
            tracing::warn!("definir conta padrão: {e}");
        }
        if let Some(app) = weak_sd.upgrade() {
            reload_account_tabs(&app, &acc_sd);
        }
    });

    let hub_tc = Arc::clone(&hub);
    let acc_tc = Arc::clone(&accounts);
    let weak_tc = weak.clone();
    let rt_tc = rt_handle.clone();
    app.on_account_toggle_connection(move |id| {
        let id = id.to_string();
        let connected = hub_tc
            .state_of(&id)
            .is_some_and(|st| matches!(st, rz_hub::AccountState::Connected));
        let hub2 = Arc::clone(&hub_tc);
        let acc2 = Arc::clone(&acc_tc);
        let weak2 = weak_tc.clone();
        rt_tc.spawn(async move {
            let res = if connected {
                hub2.disconnect_account(Some(&id)).await
            } else {
                hub2.connect_account(Some(&id)).await
            };
            if let Err(e) = res {
                tracing::warn!("alternar conexão de {id}: {e}");
            }
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(app) = weak2.upgrade() {
                    reload_account_tabs(&app, &acc2);
                }
            });
        });
    });

    let hub_rm = Arc::clone(&hub);
    let acc_rm = Arc::clone(&accounts);
    let weak_rm = weak.clone();
    let rt_rm = rt_handle.clone();
    let cc_rm = Arc::clone(&current_chat);
    app.on_account_remove(move |id| {
        // remover a conta da conversa aberta fecha a conversa — a chave
        // composta deixaria de resolver
        let (cur_acc, _) = cc_rm
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let closing = cur_acc == id.as_str();
        if closing {
            *cc_rm
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) =
                (String::new(), String::new());
        }
        let id = id.to_string();
        let hub2 = Arc::clone(&hub_rm);
        let acc2 = Arc::clone(&acc_rm);
        let weak2 = weak_rm.clone();
        rt_rm.spawn(async move {
            if let Err(e) = hub2.remove_account(&id).await {
                tracing::warn!("remover conta {id}: {e}");
            }
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(app) = weak2.upgrade() {
                    if closing {
                        app.set_current_chat_name(SharedString::from(""));
                        app.set_current_chat_jid(SharedString::from(""));
                        app.set_current_chat_account(SharedString::from(""));
                        app.set_current_chat_via(SharedString::from(""));
                        app.set_messages(ModelRc::new(VecModel::from(Vec::<MessageItem>::new())));
                    }
                    if app.get_active_account().as_str() == id {
                        app.set_active_account(SharedString::from(""));
                    }
                    reload_account_tabs(&app, &acc2);
                    let active = app.get_active_account().to_string();
                    reload_chats(&app, &acc2, &active, &ui_filter());
                }
            });
        });
    });

    let hub_rn = Arc::clone(&hub);
    let acc_rn = Arc::clone(&accounts);
    let weak_rn = weak.clone();
    app.on_account_rename(move |id, label| {
        let trimmed = label.trim();
        if !trimmed.is_empty() {
            if let Err(e) = hub_rn.rename_account(&id, trimmed) {
                tracing::warn!("renomear conta: {e}");
            }
        }
        if let Some(app) = weak_rn.upgrade() {
            reload_account_tabs(&app, &acc_rn);
            let active = app.get_active_account().to_string();
            reload_chats(&app, &acc_rn, &active, &ui_filter());
        }
    });

    let hub_col = Arc::clone(&hub);
    let acc_col = Arc::clone(&accounts);
    let weak_col = weak.clone();
    app.on_account_set_color(move |id, hex| {
        if let Err(e) = hub_col.set_account_color(&id, &hex) {
            tracing::warn!("cor da conta {id}: {e}");
            return;
        }
        if let Some(app) = weak_col.upgrade() {
            reload_account_tabs(&app, &acc_col);
            let active = app.get_active_account().to_string();
            reload_chats(&app, &acc_col, &active, &ui_filter());
        }
    });

    let acc_cfg = Arc::clone(&accounts);
    let weak_acfg = weak.clone();
    let cfg_def_sync = Arc::clone(&settings);
    app.on_account_set_setting(move |id, key, val| {
        let Some(st) = acc_cfg.store(&id) else {
            return;
        };
        let mut s = settings::AppSettings::load(&st);
        if matches!(
            key.as_str(),
            "show_delivery_status" | "send_read_receipts" | "send_typing_indicator"
        ) {
            s.set_bool_key(&st, key.as_str(), val);
        } else {
            return;
        }
        if acc_cfg.default_id().as_deref() == Some(id.as_str()) {
            let mut g = cfg_def_sync
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match key.as_str() {
                "show_delivery_status" => g.show_delivery_status = val,
                "send_read_receipts" => g.send_read_receipts = val,
                "send_typing_indicator" => g.send_typing_indicator = val,
                _ => {}
            }
        }
        if let Some(app) = weak_acfg.upgrade() {
            if key == "show_delivery_status" && acc_cfg.default_id().as_deref() == Some(id.as_str())
            {
                app.set_cfg_show_delivery_status(val);
            }
            reload_account_tabs(&app, &acc_cfg);
        }
    });

    // timer da UI: processa eventos envelopados por conta + recarrega a
    // lista quando suja. store/client/mídia são resolvidos por evento —
    // cada conta tem o seu, e a visão "Todas" mistura sem ambiguidade
    let mut dirty_chats = true;
    let mut presence_until: Option<std::time::Instant> = None;
    let mut toast_until: Option<std::time::Instant> = None;
    // tela cheia de pareamento só no primeiro uso: nenhuma conta conectada
    // e a padrão (legada) sem pareamento — contas extras usam o QR do modal
    let any_paired = accounts.entries().iter().any(|e| {
        accounts.store(&e.id).is_some_and(|st| {
            let wa_paired = st.device().ok().flatten().is_some_and(|d| d.jid.is_some());
            let tg_paired = st.tg_session().ok().flatten().is_some();
            wa_paired || tg_paired
        })
    });
    // a tela cheia de pareamento é específica de whatsapp: exige uma conta
    // wa sem pareamento — usuário só-telegram não pareado cai no shell e
    // refaz o login pelo modal, nunca numa tela de QR de whatsapp
    let any_unpaired_wa = accounts.entries().iter().any(|e| {
        e.platform == rz_hub::Platform::WhatsApp
            && accounts
                .store(&e.id)
                .is_some_and(|st| st.device().ok().flatten().is_none_or(|d| d.jid.is_none()))
    });
    // no primeiro uso quem manda é o onboarding — a tela cheia de pareamento
    // só aparece quando o QR chegar de fato (escolha whatsapp) ou em bancos
    // migrados ainda não pareados, preservando o fluxo de antes
    app.set_needs_pairing(!any_paired && any_unpaired_wa && !first_run);
    let weak3 = weak.clone();
    let acc_timer = Arc::clone(&accounts);
    let sv_timer = story_video;
    let bridged_timer = Arc::clone(&bridged);
    let hub_timer = Arc::clone(&hub);
    let ev_tx_timer = ev_tx;
    let rt_timer = rt_handle.clone();
    let cfg_timer = Arc::clone(&settings);
    let mp_timer = Arc::clone(&media_player);
    let rec_timer = Arc::clone(&recorder);
    let cam_timer = Arc::clone(&camera_stream);
    let pg_timer = Arc::clone(&pending_gifs);
    let gm_timer = Arc::clone(&group_members_cache);
    let pr_timer = Arc::clone(&pending_release);
    let tray_timer = tray_handle;
    let timer = slint::Timer::default();
    let fast_timer = slint::Timer::default();
    let cc_init = Arc::clone(&current_chat);
    let mut is_connected = false;

    // Timer rápido (~15 fps): atualiza viewfinder da câmera ao vivo, áudio e stickers animados
    // Ignora imediatamente quando a janela está escondida na bandeja para economizar CPU/bateria.
    let weak_fast = weak;
    fast_timer.start(
        slint::TimerMode::Repeated,
        std::time::Duration::from_millis(66),
        move || {
            if WINDOW_HIDDEN.load(std::sync::atomic::Ordering::Relaxed) {
                return;
            }
            let Some(app) = weak_fast.upgrade() else {
                return;
            };
            if let Ok(guard) = cam_timer.try_lock() {
                if let Some(stream) = guard.as_ref() {
                    if let Some(img) = stream.latest_image() {
                        app.set_camera_preview_image(img);
                        app.set_camera_has_frame(true);
                    }
                }
            }
            if let Ok(mut mp) = mp_timer.try_lock() {
                if mp.is_playing() {
                    if let Some((progress, label)) = mp.poll_state() {
                        app.set_playing_progress(progress);
                        app.set_playing_time(SharedString::from(label));
                    } else {
                        app.set_playing_msg_id(SharedString::from(""));
                        app.set_playing_progress(0.0);
                        app.set_playing_time(SharedString::from(""));
                    }
                }
            }
            // avança quadros de figurinhas animadas visíveis no chat ativo
            if app.get_active_tab() == 0 {
                tick_animated_stickers(&app);
            }
        },
    );

    let mut avatar_dispatched: std::collections::HashSet<(String, String)> =
        std::collections::HashSet::new();
    let mut whisper_evict_ticks: u32 = 0;

    timer.start(
        slint::TimerMode::Repeated,
        std::time::Duration::from_millis(400),
        move || {
            let Some(app) = weak3.upgrade() else { return };
            let mut dirty_messages = false;
            whisper_evict_ticks = whisper_evict_ticks.wrapping_add(1);
            if whisper_evict_ticks % 150 == 0 {
                // libera ~290 MB do Whisper local da RAM após 10 min ocioso
                transcribe::evict_idle_local_whisper(std::time::Duration::from_secs(600));
            }
            while let Ok(cmd) = tray_rx.try_recv() {
                match cmd {
                    tray::TrayCommand::Show => {
                        WINDOW_HIDDEN.store(false, std::sync::atomic::Ordering::Relaxed);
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
            // Cliques em notificações desktop (KDE Plasma / Freedesktop):
            // traz janela à frente, abre a conversa e rola direto até a mensagem
            while let Ok(target) = notif_click_rx.try_recv() {
                WINDOW_HIDDEN.store(false, std::sync::atomic::Ordering::Relaxed);
                let _ = app.show();
                app.window().with_winit_window(|w| {
                    w.set_minimized(false);
                    w.set_visible(true);
                    w.focus_window();
                });
                if let Some(st) = acc_timer.store(&target.account) {
                    let md = acc_timer.media_dir(&target.account).unwrap_or_default();
                    *current_chat
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) =
                        (target.account.clone(), target.chat_jid.clone());
                    app.set_active_tab(0);
                    let active_now = app.get_active_account().to_string();
                    if !active_now.is_empty() && active_now != target.account {
                        app.set_active_account(SharedString::from(target.account.as_str()));
                    }
                    let _ = st.chat_set_unread(&target.chat_jid, 0);
                    load_messages_into(&app, &st, &md, &target.chat_jid);
                    set_current_chat_header(&app, &st, &target.chat_jid);
                    app.set_current_chat_account(SharedString::from(target.account.as_str()));
                    app.set_current_chat_via(SharedString::from(via_label(
                        &acc_timer,
                        &target.account,
                    )));
                    app.set_highlighted_msg_id(SharedString::from(target.msg_id.as_str()));
                    scroll_to_message(&app, &target.msg_id);
                    dirty_chats = true;
                }
            }
            if let Some(r) = rec_timer.lock().unwrap_or_else(std::sync::PoisonError::into_inner).as_ref() {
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
            while let Ok(ev) = ai_ui_rx.try_recv() {
                let current_req_id = ai_session
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .request_id;
                match ev {
                    AiUiEvent::Loading {
                        req_id,
                        label,
                        open_inline_panel,
                    } => {
                        if req_id != current_req_id {
                            continue;
                        }
                        if open_inline_panel {
                            app.set_ai_panel_open(true);
                        }
                        app.set_ai_loading(true);
                        app.set_ai_provider_label(SharedString::from(label));
                        app.set_ai_result_text(SharedString::from(""));
                        app.set_ai_result_has_image(false);
                        app.set_ai_result_error(SharedString::from(""));
                        app.set_ai_security_warning(SharedString::from(""));
                    }
                    AiUiEvent::TextReady {
                        req_id,
                        label,
                        text,
                        warning,
                        open_inline_panel,
                    } => {
                        if req_id != current_req_id {
                            continue;
                        }
                        if open_inline_panel {
                            app.set_ai_panel_open(true);
                        }
                        app.set_ai_loading(false);
                        app.set_ai_provider_label(SharedString::from(label));
                        app.set_ai_result_text(SharedString::from(text));
                        app.set_ai_result_has_image(false);
                        app.set_ai_result_error(SharedString::from(""));
                        app.set_ai_security_warning(SharedString::from(
                            warning.unwrap_or_default(),
                        ));
                    }
                    AiUiEvent::ImageReady {
                        req_id,
                        label,
                        path,
                        open_inline_panel,
                    } => {
                        if req_id != current_req_id {
                            continue;
                        }
                        if open_inline_panel {
                            app.set_ai_panel_open(true);
                        }
                        app.set_ai_loading(false);
                        app.set_ai_provider_label(SharedString::from(label));
                        app.set_ai_result_text(SharedString::from(""));
                        app.set_ai_result_error(SharedString::from(""));
                        app.set_ai_security_warning(SharedString::from(""));
                        app.set_ai_assistant_caption(SharedString::from(""));
                        if let Some(img) = decode_downscaled_image(&path, 960) {
                            app.set_ai_result_image(img);
                            app.set_ai_result_has_image(true);
                        } else {
                            app.set_ai_result_has_image(false);
                            app.set_ai_result_error(SharedString::from(
                                "Imagem gerada mas não foi possível decodificar a prévia",
                            ));
                        }
                    }
                    AiUiEvent::Error {
                        req_id,
                        message,
                        open_inline_panel,
                    } => {
                        if req_id != current_req_id {
                            continue;
                        }
                        if open_inline_panel {
                            app.set_ai_panel_open(true);
                        }
                        app.set_ai_loading(false);
                        app.set_ai_result_error(SharedString::from(message));
                    }
                    AiUiEvent::ModelsLoaded {
                        text_models,
                        image_models,
                        status,
                    } => {
                        app.set_ai_models_loading(false);
                        app.set_ai_models_status(SharedString::from(status));
                        let tm: Vec<AiModelOption> = text_models
                            .into_iter()
                            .map(|m| AiModelOption {
                                id: SharedString::from(m.id),
                                label: SharedString::from(m.label),
                                is_image: m.is_image,
                                is_free: m.is_free,
                            })
                            .collect();
                        let im: Vec<AiModelOption> = image_models
                            .into_iter()
                            .map(|m| AiModelOption {
                                id: SharedString::from(m.id),
                                label: SharedString::from(m.label),
                                is_image: m.is_image,
                                is_free: m.is_free,
                            })
                            .collect();
                        app.set_ai_text_models(ModelRc::new(VecModel::from(tm)));
                        app.set_ai_image_models(ModelRc::new(VecModel::from(im)));
                    }
                    AiUiEvent::TestConnResult { ok, message } => {
                        app.set_ai_testing_conn(false);
                        app.set_cfg_ai_feedback(SharedString::from(message));
                        app.set_cfg_ai_feedback_is_error(!ok);
                    }
                    AiUiEvent::RefreshScheduler => {
                        let (cur_acc, _) = current_chat
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .clone();
                        if let Some(st) = acc_timer.store(&cur_acc) {
                            if app.get_scheduler_modal_open() {
                                reload_scheduled_jobs_ui(&app, &st);
                            }
                            if app.get_sched_msg_modal_open() {
                                reload_scheduled_msgs_ui(&app, &st);
                            }
                        }
                    }
                }
            }
            while let Ok(note) = notice_rx.try_recv() {
                if note == "reload-chat" {
                    // envio confirmado: mostra a mensagem na hora em vez de
                    // esperar a cópia DSM voltar do servidor
                    let (cur_acc, cur) = current_chat.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
                    if !cur.is_empty() {
                        if let (Some(st), Some(md)) =
                            (acc_timer.store(&cur_acc), acc_timer.media_dir(&cur_acc))
                        {
                            load_messages_into(&app, &st, &md, &cur);
                        }
                    }
                    dirty_chats = true;
                } else if note == "reload-chats" {
                    dirty_chats = true;
                } else if note == "camera-close" {
                    app.set_camera_preview_open(false);
                    app.set_camera_captured(false);
                    app.set_camera_has_frame(false);
                } else if note == "gif-results" {
                    app.set_gif_loading(false);
                    let taken_res = pg_timer.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take();
                    if let Some(res) = taken_res {
                        match res {
                            Ok(list) => {
                                let items: Vec<GifItem> = list
                                    .into_iter()
                                    .filter_map(|g| {
                                        let thumb = load_cached_image(
                                            &g.thumb_path.to_string_lossy(),
                                            160,
                                        )?;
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
                    if let Some((cl, st)) = default_wa(&acc_timer) {
                        load_my_profile(&app, &cl, &st);
                    }
                } else if let Some(msg) = note.strip_prefix("forward-ok:") {
                    app.set_forward_status(SharedString::from(msg));
                } else if let Some(msg) = note.strip_prefix("group-feedback:") {
                    app.set_group_feedback(SharedString::from(msg));
                } else if note == "group-members" {
                    let (_, cur) = current_chat.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
                    apply_group_members_to_ui(&app, &gm_timer, &cur);
                } else if note == "group-renamed" {
                    let (cur_acc, cur) = current_chat.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
                    if !cur.is_empty() {
                        if let Some(st) = acc_timer.store(&cur_acc) {
                            set_current_chat_header(&app, &st, &cur);
                        }
                    }
                    app.set_group_feedback(SharedString::from("Nome do grupo atualizado!"));
                    dirty_chats = true;
                } else if note == "reload-stories" {
                    reload_stories(&app, &acc_timer, None, true);
                    if app.get_active_tab() == 2 && !app.get_story_video_active() {
                        sync_story_video_playback(&app, &sv_timer, &app.as_weak());
                    }
                } else if note == "reload-accounts" {
                    reload_account_tabs(&app, &acc_timer);
                } else if note == "older-loaded" {
                    app.set_chat_loading_older(false);
                    let (cur_acc, cur) = current_chat
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .clone();
                    if !cur.is_empty() {
                        if let (Some(st), Some(md)) =
                            (acc_timer.store(&cur_acc), acc_timer.media_dir(&cur_acc))
                        {
                            load_messages_into(&app, &st, &md, &cur);
                        }
                    }
                } else if note == "update-found" {
                    app.set_update_busy(false);
                    let rel_cloned = pr_timer.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
                    if let Some(rel) = rel_cloned {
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
            // pontes de contas novas (adicionadas pelo modal ou pelo CLI)
            spawn_account_bridges(&hub_timer, &bridged_timer, &ev_tx_timer);
            while let Ok(ev) = ev_rx.try_recv() {
                match ev {
                    UiEvent::Tg(account, tg_ev) => {
                        use rz_telegram::TgEvent as T;
                        match tg_ev {
                            T::QrToken(token) => {
                                let payload = format!("tg://login?token={token}");
                                route_qr_to_ui(&app, &account, &payload, &pending_add, &acc_timer);
                            }
                            T::Message(msg) => {
                                dirty_chats = true;
                                let Some(st) = acc_timer.store(&account) else { continue };
                                let (cur_acc, cur) = current_chat.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
                                let cfg_snap = cfg_timer.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
                                let open_here = cur_acc == account && cur == msg.chat;
                                if open_here {
                                    dirty_messages = true;
                                    if !msg.from_me {
                                        let _ = st.chat_set_unread(&cur, 0);
                                    }
                                }
                                // notificação com prefixo da conta — em multi-conta
                                // o usuário precisa saber onde caiu a mensagem
                                if !msg.from_me && !open_here && cfg_snap.notifications_enabled {
                                    notify_tg(
                                        &msg,
                                        &st,
                                        &account,
                                        &acc_timer,
                                        cfg_snap.notifications_preview,
                                        &notif_click_tx,
                                    );
                                }
                            }
                            T::Authorized { .. } => {
                                app.set_needs_pairing(false);
                                finish_add_modal(&app, &account, &pending_add);
                                dirty_chats = true;
                            }
                            T::StateChanged(state) => {
                                let st_name = format!("{state:?}").to_lowercase();
                                if matches!(state, rz_telegram::TgState::Connected) {
                                    app.set_needs_pairing(false);
                                    finish_add_modal(&app, &account, &pending_add);
                                    dirty_chats = true;
                                }
                                let _ = &st_name;
                                reload_account_tabs(&app, &acc_timer);
                            }
                            T::ChatInvalidated => {
                                dirty_chats = true;
                            }
                            T::MessageEdited { .. }
                            | T::MessagesDeleted { .. }
                            | T::AvatarReady { .. } => {
                                let (cur_acc, cur) = current_chat.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
                                if cur_acc == account && !cur.is_empty() {
                                    dirty_messages = true;
                                }
                                dirty_chats = true;
                            }
                            T::LoggedOut => {
                                app.set_status_text(SharedString::from(format!(
                                    "[{account}] sessão telegram encerrada"
                                )));
                                reload_account_tabs(&app, &acc_timer);
                            }
                        }
                    }
                    UiEvent::Wa(account, wa_ev) => {
                        let Some(store_ev) = acc_timer.store(&account) else {
                            continue;
                        };
                        match wa_ev {
                            Event::QrCode(qr) => {
                                route_qr_to_ui(&app, &account, &qr, &pending_add, &acc_timer);
                            }
                            Event::PairSuccess { jid } => {
                                app.set_status_text(SharedString::from(format!(
                                    "[{account}] pareado: {jid}"
                                )));
                                app.set_needs_pairing(false);
                                finish_add_modal(&app, &account, &pending_add);
                                dirty_chats = true;
                            }
                            Event::Connected => {
                                app.set_connected(true);
                                app.set_needs_pairing(false);
                                app.set_status_text(SharedString::from(format!(
                                    "[{account}] conectado"
                                )));
                                dirty_chats = true;
                                is_connected = true;
                                reload_account_tabs(&app, &acc_timer);
                                if let Some(client) = acc_timer.wa(&account) {
                                    if let Some((cl, st)) = default_wa(&acc_timer) {
                                        load_my_profile(&app, &cl, &st);
                                    }
                                    if let Some(own_jid) = client.device().jid {
                                        let own = own_jid
                                            .parse::<rz_client::Jid>()
                                            .map(|p| p.to_non_ad().to_string())
                                            .unwrap_or(own_jid);
                                        let c = client;
                                        rt_timer.spawn(async move {
                                            rz_client::avatar::fetch_profile_picture_bg(&c, &own);
                                        });
                                    }
                                }
                            }
                            Event::Disconnected { reason } => {
                                app.set_status_text(SharedString::from(format!(
                                    "[{account}] desconectado: {reason}"
                                )));
                                reload_account_tabs(&app, &acc_timer);
                            }
                            Event::LoggedOut => {
                                app.set_status_text(SharedString::from(format!(
                                    "[{account}] sessão revogada — pareie de novo"
                                )));
                                reload_account_tabs(&app, &acc_timer);
                            }
                            Event::Message(msg) => {
                                dirty_chats = true;
                                let (cur_acc, cur) = current_chat.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
                                let cfg_snap = cfg_timer.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
                                let open_here = cur_acc == account && cur == msg.chat;
                                if open_here {
                                    dirty_messages = true;
                                    // conversa aberta: não vira badge e já sai lida (se habilitado)
                                    if !msg.from_me {
                                        let _ = store_ev.chat_set_unread(&cur, 0);
                                        if settings::AppSettings::load(&store_ev).send_read_receipts {
                                            if let Some(client) = acc_timer.wa(&account) {
                                                let chat = cur;
                                                let mid = msg.id.clone();
                                                rt_timer.spawn(async move {
                                                    if let Ok(j) = chat.parse() {
                                                        let _ = send_read_receipt(
                                                            &client, &j, &[mid], None,
                                                        )
                                                        .await;
                                                    }
                                                });
                                            }
                                        }
                                    }
                                }
                                // notificação desktop só faz sentido para outras
                                // conversas — e Status só notifica se explicitamente habilitado
                                let status_allowed =
                                    msg.chat != "status@broadcast" || cfg_snap.notify_status;
                                if !msg.from_me
                                    && !open_here
                                    && cfg_snap.notifications_enabled
                                    && status_allowed
                                {
                                    let label = acc_timer
                                        .entry(&account)
                                        .map(|e| e.label)
                                        .unwrap_or_default();
                                    notify(
                                        &msg,
                                        &store_ev,
                                        &account,
                                        cfg_snap.notifications_preview,
                                        &label,
                                        &notif_click_tx,
                                    );
                                }
                            }
                            Event::HistorySyncProgress { total, .. } => {
                                dirty_chats = true;
                                reload_account_tabs(&app, &acc_timer);
                                if total >= 100 {
                                    app.set_status_text(SharedString::from(""));
                                } else {
                                    app.set_status_text(SharedString::from(format!(
                                        "[{account}] sincronizando histórico… {total}%"
                                    )));
                                    toast_until = Some(
                                        std::time::Instant::now()
                                            + std::time::Duration::from_secs(12),
                                    );
                                }
                            }
                            Event::OfflineSyncCompleted { .. } => {
                                dirty_chats = true;
                                app.set_status_text(SharedString::from(""));
                            }
                            Event::MediaReady { chat, .. } => {
                                let (cur_acc, cur) = current_chat.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
                                if cur_acc == account && cur == chat {
                                    dirty_messages = true;
                                }
                            }
                            Event::AvatarReady { chat, .. } => {
                                dirty_chats = true;
                                let (cur_acc, cur) = current_chat.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
                                if cur_acc == account && cur == chat {
                                    set_current_chat_header(&app, &store_ev, &cur);
                                }
                            }
                            Event::IdentityChanged { address } => {
                                tracing::warn!("código de segurança mudou para {address}");
                                if cfg_timer.lock().unwrap_or_else(std::sync::PoisonError::into_inner).notifications_enabled {
                                    let _ = notify_rust::Notification::new()
                                        .summary("Pulso — Segurança")
                                        .body(&format!(
                                            "A chave de criptografia de {address} mudou. Verifique o código de segurança se não esperava esta alteração."
                                        ))
                                        .show();
                                }
                            }
                            Event::AppStateSynced => {
                                dirty_chats = true;
                                let (cur_acc, cur) = current_chat.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
                                if cur_acc == account && !cur.is_empty() {
                                    dirty_messages = true;
                                }
                            }
                            Event::Presence { chat, state, .. } => {
                                let (cur_acc, cur) = current_chat.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
                                if cur_acc == account && cur == chat {
                                    let (label, timeout) = match state.as_str() {
                                        "composing" => ("digitando…", true),
                                        "recording" => ("gravando áudio…", true),
                                        "available" => ("online", false),
                                        _ => ("", false),
                                    };
                                    app.set_presence_text(SharedString::from(label));
                                    presence_until = if timeout {
                                        Some(
                                            std::time::Instant::now()
                                                + std::time::Duration::from_secs(10),
                                        )
                                    } else {
                                        None
                                    };
                                }
                            }
                            Event::Receipt { chat, .. }
                            | Event::Reaction { chat, .. }
                            | Event::MessageRevoked { chat, .. }
                            | Event::MessageEdited { chat, .. } => {
                                let (cur_acc, cur) = current_chat.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
                                if cur_acc == account && cur == chat {
                                    dirty_messages = true;
                                }
                                dirty_chats = true;
                            }
                            _ => {}
                        }
                    }
                }
            }
            if dirty_messages {
                let (cur_acc, cur) = current_chat
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone();
                if !cur.is_empty() {
                    if let Some(st) = acc_timer.store(&cur_acc) {
                        let md = acc_timer.media_dir(&cur_acc).unwrap_or_default();
                        load_messages_into(&app, &st, &md, &cur);
                    }
                }
            }
            if dirty_chats {
                dirty_chats = false;
                let active = app.get_active_account().to_string();
                reload_chats(&app, &acc_timer, &active, &ui_filter());
                reload_account_tabs(&app, &acc_timer);
                tray_timer.set_unread(app.get_total_unread());
                // avatares faltando: dispara no máximo uma vez por (conta, chat) na sessão
                if is_connected {
                    for entry in acc_timer.entries() {
                        if entry.platform != rz_hub::Platform::WhatsApp {
                            continue;
                        }
                        let Some(client) = acc_timer.wa(&entry.id) else {
                            continue;
                        };
                        let Some(store) = acc_timer.store(&entry.id) else {
                            continue;
                        };
                        if let Ok(mut chats) = store.chats() {
                            chats.retain(|(j, _, ts, _)| j != "status@broadcast" && *ts > 0);
                            chats.sort_by_key(|(_, _, ts, _)| std::cmp::Reverse(*ts));
                            for (jid, _, _, _) in chats.into_iter().take(50) {
                                if !avatar_dispatched.insert((entry.id.clone(), jid.clone())) {
                                    continue;
                                }
                                let client = client.clone();
                                rt_timer.spawn(async move {
                                    rz_client::avatar::fetch_profile_picture_bg(&client, &jid);
                                });
                            }
                        }
                    }
                }
            }
        },
    );

    // carga inicial — perfil próprio e stories seguem a conta whatsapp
    // principal; a lista já nasce agregando todas as contas ("Todas")
    if let Some((cl, st)) = default_wa(&accounts) {
        load_my_profile(&app, &cl, &st);
    }
    reload_stories(&app, &accounts, None, false);
    let reopen_last = settings
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .reopen_last_chat;
    reload_chats(&app, &accounts, "", "");
    reload_account_tabs(&app, &accounts);
    if reopen_last {
        // última conversa é por conta — cada store guarda a sua no formato
        // "conta|jid"; a da conta padrão manda na reabertura
        if let Some(def) = accounts.default_id() {
            if let Some(store) = accounts.store(&def) {
                if let Ok(Some(last)) = store.kv_get("ui:last_chat") {
                    if let Ok(last) = String::from_utf8(last) {
                        let mut parts = last.splitn(2, '|');
                        let (acc, jid) = match (parts.next(), parts.next()) {
                            (Some(a), Some(j)) => (a.to_string(), j.to_string()),
                            _ => (def.clone(), last.clone()), // formato legado sem conta
                        };
                        if !jid.is_empty() {
                            let acc_store =
                                accounts.store(&acc).unwrap_or_else(|| Arc::clone(&store));
                            let md = accounts.media_dir(&acc).unwrap_or_default();
                            *cc_init
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner) =
                                (acc.clone(), jid.clone());
                            load_messages_into(&app, &acc_store, &md, &jid);
                            set_current_chat_header(&app, &acc_store, &jid);
                            app.set_current_chat_account(SharedString::from(acc.as_str()));
                            app.set_current_chat_via(SharedString::from(via_label(
                                &accounts, &acc,
                            )));
                            if jid.ends_with("@g.us") {
                                if let Some(c) = accounts.wa(&acc) {
                                    let s2 = Arc::clone(&acc_store);
                                    let gm = Arc::clone(&group_members_cache);
                                    let n = notice_tx;
                                    let l = jid;
                                    rt_handle.spawn(async move {
                                        if let Ok(gjid) = l.parse::<rz_client::Jid>() {
                                            if let Ok(members) =
                                                rz_client::group_members(&c, &gjid).await
                                            {
                                                let names = resolve_member_names(&c, &s2, &members);
                                                gm.lock()
                                                    .unwrap_or_else(
                                                        std::sync::PoisonError::into_inner,
                                                    )
                                                    .insert(l, names);
                                                let _ = n.send("group-members".to_string());
                                            }
                                        }
                                    });
                                }
                            }
                        }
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
            child.wait().is_ok_and(|s| s.success())
        };
        #[cfg(windows)]
        {
            if !try_one("clip", &[]) {
                tracing::warn!("não foi possível copiar para a área de transferência (clip)");
            }
        }
        #[cfg(target_os = "macos")]
        {
            if !try_one("pbcopy", &[]) {
                tracing::warn!("não foi possível copiar para a área de transferência (pbcopy)");
            }
        }
        #[cfg(not(any(windows, target_os = "macos")))]
        if !try_one("wl-copy", &[])
            && !try_one("xclip", &["-selection", "clipboard"])
            && !try_one("xsel", &["--clipboard", "--input"])
        {
            tracing::warn!("não foi possível copiar: nem wl-copy, xclip nem xsel disponíveis");
        }
    });
}

fn notify(
    msg: &rz_client::IncomingMessage,
    store: &Store,
    account: &str,
    show_preview: bool,
    account_label: &str,
    click_tx: &std_mpsc::Sender<notifications::NotificationTarget>,
) {
    if store.chat_is_muted(&msg.chat, now_ts()) {
        return;
    }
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
    let summary = if account_label.is_empty() {
        summary
    } else {
        format!("[WA · {account_label}] {summary}")
    };
    notifications::show_message_notification(
        &summary,
        &body,
        notifications::NotificationTarget {
            account: account.to_string(),
            chat_jid: msg.chat.clone(),
            msg_id: msg.id.clone(),
        },
        click_tx.clone(),
    );
}

static WINDOW_HIDDEN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Carrega e redimensiona uma imagem com cache LRU + negative cache (invalidado por mtime/tamanho).
/// Evita re-decodificar arquivos ausentes/corrompidos e reduz drasticamente o consumo de RAM.
fn load_cached_image(path: &str, max_dim: u32) -> Option<slint::Image> {
    use std::collections::{HashMap, VecDeque};
    const MAX_ENTRIES: usize = 320;

    #[derive(Clone, Hash, PartialEq, Eq)]
    struct CacheKey {
        path: String,
        max_dim: u32,
        len: u64,
        mtime: u64,
    }

    struct LruImageCache {
        map: HashMap<CacheKey, Option<slint::Image>>,
        order: VecDeque<CacheKey>,
    }

    thread_local! {
        static IMG_CACHE: std::cell::RefCell<LruImageCache> =
            std::cell::RefCell::new(LruImageCache {
                map: HashMap::new(),
                order: VecDeque::new(),
            });
    }

    if path.is_empty() {
        return None;
    }
    let meta = std::fs::metadata(path).ok();
    let (len, mtime) = meta.map_or((0, 0), |m| {
        let mt = m
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_secs());
        (m.len(), mt)
    });
    let key = CacheKey {
        path: path.to_string(),
        max_dim,
        len,
        mtime,
    };

    IMG_CACHE.with(|c| {
        if let Some(cached) = c.borrow().map.get(&key) {
            return cached.clone();
        }
        let decoded = if len == 0 {
            None
        } else {
            decode_downscaled_image(std::path::Path::new(path), max_dim)
        };
        let mut cache = c.borrow_mut();
        while cache.order.len() >= MAX_ENTRIES {
            if let Some(old) = cache.order.pop_front() {
                cache.map.remove(&old);
            }
        }
        cache.order.push_back(key.clone());
        cache.map.insert(key, decoded.clone());
        decoded
    })
}

fn decode_downscaled_image(path: &std::path::Path, max_dim: u32) -> Option<slint::Image> {
    let bytes = std::fs::read(path).ok()?;
    let img = image::load_from_memory(&bytes).ok()?;
    let (w, h) = (img.width(), img.height());
    let rgba = if max_dim > 0 && (w > max_dim || h > max_dim) {
        let resized = img.resize(max_dim, max_dim, image::imageops::FilterType::Nearest);
        resized.to_rgba8()
    } else {
        img.to_rgba8()
    };
    let (rw, rh) = rgba.dimensions();
    let mut pb = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(rw, rh);
    pb.make_mut_bytes().copy_from_slice(rgba.as_raw());
    Some(slint::Image::from_rgba8(pb))
}

fn load_cached_avatar_path(path: &str) -> Option<slint::Image> {
    load_cached_image(path, 96)
}

fn is_webp_path(path: &str) -> bool {
    std::path::Path::new(path)
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("webp"))
}

/// Converte um sticker `.webp` já salvo em disco para `.png` irmão, pois o
/// renderer do Slint não decodifica `WebP` (estático ou animado).
fn ensure_webp_sticker_png(webp_path: &str) -> Option<String> {
    let p = std::path::Path::new(webp_path);
    if !p.exists() {
        return None;
    }
    let png = p.with_extension("png");
    if png.exists() {
        return Some(png.to_string_lossy().into_owned());
    }
    let ok_ff = std::process::Command::new("ffmpeg")
        .args(["-y", "-loglevel", "quiet", "-i"])
        .arg(p)
        .args(["-frames:v", "1"])
        .arg(&png)
        .output()
        .is_ok_and(|o| o.status.success());
    if ok_ff && png.exists() {
        return Some(png.to_string_lossy().into_owned());
    }
    let ok_py = std::process::Command::new("python3")
        .args([
            "-c",
            "import sys; from PIL import Image; Image.open(sys.argv[1]).convert('RGBA').save(sys.argv[2])",
        ])
        .arg(p)
        .arg(&png)
        .output()
        .is_ok_and(|o| o.status.success());
    if ok_py && png.exists() {
        return Some(png.to_string_lossy().into_owned());
    }
    None
}

/// Gera thumbnail `.thumb.jpg` para um vídeo já baixado em disco caso ainda não
/// exista.
fn ensure_video_thumb(video_path: &str, thumb_path: &std::path::Path) -> bool {
    if thumb_path.exists() {
        return true;
    }
    if !std::path::Path::new(video_path).exists() {
        return false;
    }
    std::process::Command::new("ffmpeg")
        .args([
            "-y",
            "-loglevel",
            "quiet",
            "-i",
            video_path,
            "-vframes",
            "1",
            "-q:v",
            "4",
        ])
        .arg(thumb_path)
        .output()
        .is_ok_and(|o| o.status.success())
        && thumb_path.exists()
}

/// Baixa sob demanda mídias ausentes em disco (vindas do `HistorySync` ou
/// `status_v3_messages`) para as mensagens informadas, deduplicando por `msg_id`.
async fn download_missing_wa_media(
    client: &Client,
    store: &Arc<Store>,
    msgs: &[rz_store::StoredMessage],
    notice: &std_mpsc::Sender<String>,
    is_stories: bool,
) {
    static INFLIGHT: std::sync::LazyLock<std::sync::Mutex<std::collections::HashSet<String>>> =
        std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashSet::new()));

    let mut downloaded_any = false;
    let mut count = 0usize;
    let media_dir = client.media_dir().to_path_buf();
    for m in msgs {
        if count >= 25 {
            break;
        }
        if !matches!(
            m.kind.as_str(),
            "image" | "video" | "audio" | "ptt" | "sticker"
        ) {
            continue;
        }
        if let Some(existing) = m
            .media_path
            .as_deref()
            .filter(|p| !p.is_empty() && std::path::Path::new(p).exists())
        {
            // repara stickers .webp antigos, áudio embutido de stickers e vídeos sem thumbnail já em disco
            if m.kind == "sticker" {
                if let Some(raw) = m.raw.as_deref() {
                    if sticker_anim::resolve_sticker_audio(&media_dir, &m.msg_id, Some(existing))
                        .is_none()
                    {
                        if let Ok(Some(_)) =
                            rz_client::download_sticker_audio_if_present(client, raw, &m.msg_id)
                                .await
                        {
                            downloaded_any = true;
                        }
                    }
                }
                if is_webp_path(existing) {
                    let existing_owned = existing.to_string();
                    if let Ok(Some(png)) = tokio::task::spawn_blocking(move || {
                        ensure_webp_sticker_png(&existing_owned)
                    })
                    .await
                    {
                        let _ = store.message_set_media_path_in_chat(&m.chat_jid, &m.msg_id, &png);
                        downloaded_any = true;
                    }
                }
            } else if m.kind == "video" {
                let thumb = media_dir.join(format!("{}.thumb.jpg", m.msg_id));
                if !thumb.exists() {
                    let existing_owned = existing.to_string();
                    if tokio::task::spawn_blocking(move || {
                        ensure_video_thumb(&existing_owned, &thumb)
                    })
                    .await
                    .unwrap_or(false)
                    {
                        downloaded_any = true;
                    }
                }
            }
            continue;
        }
        let Some(raw) = m.raw.as_deref() else {
            continue;
        };
        {
            let mut set = INFLIGHT
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !set.insert(m.msg_id.clone()) {
                continue;
            }
        }
        count += 1;
        if let Ok(path) = rz_client::debug_download_media(client, raw, &m.msg_id).await {
            let _ = store.message_set_media_path_in_chat(&m.chat_jid, &m.msg_id, &path);
            downloaded_any = true;
        }
        INFLIGHT
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&m.msg_id);
    }
    if downloaded_any {
        let _ = notice.send(if is_stories {
            "reload-stories".to_string()
        } else {
            "reload-chat".to_string()
        });
    }
}

/// Baixa sob demanda mídias ausentes em disco de mensagens do Telegram
/// (fotos, vídeos, figurinhas, áudios), transcodificando stickers `.webp`
/// para `.png` e gerando thumbnails `.thumb.jpg` para vídeos.
async fn download_missing_tg_media(
    tg: &rz_telegram::TgClient,
    store: &Arc<Store>,
    msgs: &[rz_store::StoredMessage],
    notice: &std_mpsc::Sender<String>,
) {
    static INFLIGHT_TG: std::sync::LazyLock<std::sync::Mutex<std::collections::HashSet<String>>> =
        std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashSet::new()));

    let mut downloaded_any = false;
    let mut count = 0usize;
    for m in msgs {
        if count >= 20 {
            break;
        }
        if !matches!(
            m.kind.as_str(),
            "image" | "video" | "gif" | "audio" | "ptt" | "sticker" | "media"
        ) {
            continue;
        }
        if let Some(existing) = m
            .media_path
            .as_deref()
            .filter(|p| !p.is_empty() && std::path::Path::new(p).exists())
        {
            if m.kind == "sticker" && is_webp_path(existing) {
                let existing_owned = existing.to_string();
                if let Ok(Some(png)) =
                    tokio::task::spawn_blocking(move || ensure_webp_sticker_png(&existing_owned))
                        .await
                {
                    let _ = store.message_set_media_path_in_chat(&m.chat_jid, &m.msg_id, &png);
                    downloaded_any = true;
                }
            } else if matches!(m.kind.as_str(), "video" | "gif") {
                if let Some(parent) = std::path::Path::new(existing).parent() {
                    let thumb = parent.join(format!("{}.thumb.jpg", m.msg_id));
                    if !thumb.exists() {
                        let existing_owned = existing.to_string();
                        if tokio::task::spawn_blocking(move || {
                            ensure_video_thumb(&existing_owned, &thumb)
                        })
                        .await
                        .unwrap_or(false)
                        {
                            downloaded_any = true;
                        }
                    }
                }
            }
            continue;
        }
        let Ok(id) = m.msg_id.parse::<i32>() else {
            continue;
        };
        let key = format!("{}:{}", m.chat_jid, m.msg_id);
        {
            let mut set = INFLIGHT_TG
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !set.insert(key.clone()) {
                continue;
            }
        }
        count += 1;
        if let Ok(mut path) = tg.download_media(&m.chat_jid, id).await {
            if m.kind == "sticker" && is_webp_path(&path) {
                let orig = path.clone();
                if let Ok(Some(png)) =
                    tokio::task::spawn_blocking(move || ensure_webp_sticker_png(&orig)).await
                {
                    path = png;
                }
            } else if matches!(m.kind.as_str(), "video" | "gif") {
                if let Some(parent) = std::path::Path::new(&path).parent() {
                    let thumb = parent.join(format!("{}.thumb.jpg", m.msg_id));
                    let orig = path.clone();
                    let _ = tokio::task::spawn_blocking(move || ensure_video_thumb(&orig, &thumb))
                        .await;
                }
            }
            let _ = store.message_set_media_path_in_chat(&m.chat_jid, &m.msg_id, &path);
            downloaded_any = true;
        }
        INFLIGHT_TG
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&key);
    }
    if downloaded_any {
        let _ = notice.send("reload-chat".to_string());
    }
}

fn spawn_missing_story_media(
    accounts: &Accounts,
    rt: &tokio::runtime::Handle,
    notice: &std_mpsc::Sender<String>,
    priority_author: Option<&str>,
) {
    let now_ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);
    for entry in accounts.entries() {
        if entry.platform != rz_hub::Platform::WhatsApp {
            continue;
        }
        let (Some(client), Some(store)) = (accounts.wa(&entry.id), accounts.store(&entry.id))
        else {
            continue;
        };
        let mut active_stories: Vec<rz_store::StoredMessage> = store
            .messages_for_chat("status@broadcast", 200, None)
            .unwrap_or_default()
            .into_iter()
            .filter(|m| is_story_active(m.ts, &m.kind, now_ts))
            .collect();
        if active_stories.is_empty() {
            continue;
        }
        // prioriza os status do autor selecionado antes dos demais contatos
        if let Some(prio) = priority_author {
            active_stories.sort_by_key(|m| {
                let canonical = match m.sender.split_once('@') {
                    Some((u, s)) => format!("{}@{}", u.split(':').next().unwrap_or(u), s),
                    None => m.sender.clone(),
                };
                i32::from(canonical != prio)
            });
        }
        let notice2 = notice.clone();
        rt.spawn(async move {
            download_missing_wa_media(&client, &store, &active_stories, &notice2, true).await;
        });
    }
}

fn avatar_image(store: &Store, jid: &str) -> (slint::Image, bool) {
    let try_load = |target: &str| {
        store
            .kv_get(&format!("avatar:{target}"))
            .ok()
            .flatten()
            .and_then(|b| String::from_utf8(b).ok())
            .and_then(|p| load_cached_avatar_path(&p))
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
    let digits: String = raw.chars().filter(char::is_ascii_digit).collect();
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
                .map_or_else(|_| j.to_string(), |p| p.to_non_ad().to_string())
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
        .unwrap_or_else(std::sync::PoisonError::into_inner)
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

/// Status (Stories) do `WhatsApp` expiram em 24 horas e ignoram entradas revogadas/ocultas.
fn is_story_active(ts: i64, kind: &str, now_ts: i64) -> bool {
    if kind == "revoked" || kind == "hidden" || ts <= 0 {
        return false;
    }
    now_ts.saturating_sub(ts) < STORY_TTL_SECS
}

fn is_story_seen(store: &Store, msg_id: &str) -> bool {
    store
        .kv_get(&format!("story_seen:{msg_id}"))
        .ok()
        .flatten()
        .is_some()
}

fn mark_story_seen(accounts: &Accounts, msg_id: &str) {
    if msg_id.is_empty() {
        return;
    }
    let key = format!("story_seen:{msg_id}");
    for entry in accounts.entries() {
        if entry.platform == rz_hub::Platform::WhatsApp {
            if let Some(store) = accounts.store(&entry.id) {
                let _ = store.kv_set(&key, b"1");
            }
        }
    }
}

fn sync_story_video_playback(
    app: &AppWindow,
    player: &video_player::VideoPlayer,
    weak: &slint::Weak<AppWindow>,
) {
    if app.get_active_tab() != 2 {
        player.stop(Some(weak));
        return;
    }
    let idx = app.get_story_index();
    let entries = app.get_story_entries();
    if idx >= 0 {
        if let Some(entry) = entries.row_data(idx as usize) {
            if entry.kind.as_str() == "video" {
                let path = entry.media_path.to_string();
                if !path.is_empty() && std::path::Path::new(&path).exists() {
                    let muted = app.get_story_video_muted();
                    player.play(weak.clone(), path, 0.0, muted);
                    return;
                }
            }
        }
    }
    player.stop(Some(weak));
}

fn mark_current_story_seen(app: &AppWindow, accounts: &Accounts) {
    let idx = app.get_story_index();
    if idx < 0 {
        return;
    }
    let entries = app.get_story_entries();
    if let Some(entry) = entries.row_data(idx as usize) {
        mark_story_seen(accounts, entry.msg_id.as_str());
    }
}

/// carrega Status / Stories recebidos (`status@broadcast`) agregando todas as
/// contas `WhatsApp` (ou só a conta selecionada na aba ativa)
fn reload_stories(
    app: &AppWindow,
    accounts: &Accounts,
    selected_author: Option<&str>,
    preserve_index: bool,
) {
    let now_ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);
    let active_acc = app.get_active_account().to_string();
    let story_filter = app.get_story_filter();
    let prev_index = app.get_story_index();
    let own_jid = default_wa(accounts)
        .and_then(|(cl, _)| cl.device().jid)
        .map_or_else(
            || "me@s.whatsapp.net".into(),
            |j| {
                j.parse::<rz_client::Jid>()
                    .map(|p| p.to_non_ad().to_string())
                    .unwrap_or(j)
            },
        );
    app.set_my_story_jid(SharedString::from(own_jid.as_str()));

    let mut grouped: std::collections::BTreeMap<
        String,
        Vec<(rz_store::StoredMessage, Arc<Store>, std::path::PathBuf)>,
    > = std::collections::BTreeMap::new();
    let mut latest_ts: std::collections::HashMap<String, i64> = std::collections::HashMap::new();
    let mut author_store: std::collections::HashMap<String, Arc<Store>> =
        std::collections::HashMap::new();
    let mut seen_ids: std::collections::HashSet<String> = std::collections::HashSet::new();

    for entry in accounts.entries() {
        if entry.platform != rz_hub::Platform::WhatsApp {
            continue;
        }
        if !active_acc.is_empty() && entry.id != active_acc {
            continue;
        }
        let Some(store) = accounts.store(&entry.id) else {
            continue;
        };
        let media_dir = accounts.media_dir(&entry.id).unwrap_or_default();
        let msgs = store
            .messages_for_chat("status@broadcast", 200, None)
            .unwrap_or_default();
        for m in msgs {
            if !is_story_active(m.ts, &m.kind, now_ts) || !seen_ids.insert(m.msg_id.clone()) {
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
            let ts_entry = latest_ts.entry(canonical.clone()).or_insert(0);
            if m.ts > *ts_entry {
                *ts_entry = m.ts;
            }
            author_store
                .entry(canonical.clone())
                .or_insert_with(|| Arc::clone(&store));
            grouped
                .entry(canonical)
                .or_default()
                .push((m, Arc::clone(&store), media_dir.clone()));
        }
    }

    // "Meu status" fica separado no topo da sidebar
    let my_count = grouped.get(&own_jid).map_or(0, |v| v.len() as i32);
    let my_time = latest_ts
        .get(&own_jid)
        .copied()
        .map(fmt_chat_ts)
        .unwrap_or_default();
    app.set_my_story_count(my_count);
    app.set_my_story_time(SharedString::from(my_time));

    let mut total_unseen_authors: i32 = 0;
    let mut authors_vec: Vec<(bool, i64, StoryAuthor)> = grouped
        .iter()
        .filter(|(jid, _)| *jid != &own_jid)
        .map(|(jid, list)| {
            let st = author_store.get(jid);
            let name = st.map_or_else(|| jid.clone(), |s| chat_display_name(s, jid));
            let ts = latest_ts.get(jid).copied().unwrap_or(0);
            let (avatar, has_avatar) = st.map(|s| avatar_image(s, jid)).unwrap_or_default();
            let unseen_count = list
                .iter()
                .filter(|(m, s, _)| !is_story_seen(s, &m.msg_id))
                .count() as i32;
            let seen = unseen_count == 0;
            if !seen {
                total_unseen_authors += 1;
            }
            (
                seen,
                ts,
                StoryAuthor {
                    jid: SharedString::from(jid.as_str()),
                    name: SharedString::from(name.as_str()),
                    initial: SharedString::from(initial_of(&name)),
                    color_index: avatar_color_index(jid),
                    avatar,
                    has_avatar,
                    count: list.len() as i32,
                    unseen_count,
                    seen,
                    latest_time: SharedString::from(fmt_chat_ts(ts)),
                },
            )
        })
        .collect();
    app.set_story_unseen_authors(total_unseen_authors);

    // não vistos primeiro, depois mais recentes
    authors_vec.sort_by_key(|(seen, ts, _)| (*seen, -*ts));
    let authors: Vec<StoryAuthor> = authors_vec
        .into_iter()
        .filter(|(seen, _, _)| match story_filter {
            1 => !*seen,
            2 => *seen,
            _ => true,
        })
        .map(|(_, _, a)| a)
        .collect();

    let chosen = selected_author
        .map(std::string::ToString::to_string)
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
        list.sort_by_key(|(m, _, _)| m.ts);
        let author_name = if chosen == own_jid {
            "Meu status".to_string()
        } else {
            author_store
                .get(&chosen)
                .map_or_else(|| chosen.clone(), |s| chat_display_name(s, &chosen))
        };
        for (m, st_m, media_dir) in list {
            let img_path = if m.kind == "video" {
                let tp = media_dir.join(format!("{}.thumb.jpg", m.msg_id));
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
            let is_seen = is_story_seen(&st_m, &m.msg_id);
            entries.push(StoryEntry {
                msg_id: SharedString::from(m.msg_id.as_str()),
                author_name: SharedString::from(author_name.as_str()),
                timestamp: SharedString::from(fmt_time(m.ts)),
                text: SharedString::from(m.body.unwrap_or_default()),
                kind: SharedString::from(m.kind.as_str()),
                media,
                has_media,
                media_path: SharedString::from(m.media_path.unwrap_or_default()),
                seen: is_seen,
            });
        }
    }

    let next_idx = if preserve_index && !entries.is_empty() {
        prev_index.clamp(0, (entries.len() as i32).saturating_sub(1))
    } else if story_filter == 1 {
        entries.iter().position(|e| !e.seen).map_or(0, |i| i as i32)
    } else {
        0
    };
    app.set_story_authors(ModelRc::new(VecModel::from(authors)));
    app.set_selected_story_author(SharedString::from(chosen));
    app.set_story_index(next_idx);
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
    let (pinned, mute_until) = store.chat_meta(jid).unwrap_or((false, 0));
    app.set_current_chat_pinned(pinned);
    app.set_current_chat_muted(mute_until > now_ts());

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

/// Converte `#RRGGBB` em `(cor sólida, fundo translúcido, hex normalizado)`.
fn parse_badge_hex(hex: &str) -> (slint::Color, slint::Color, String) {
    let trimmed = hex.trim();
    if trimmed.len() == 7 && trimmed.starts_with('#') {
        if let (Ok(r), Ok(g), Ok(b)) = (
            u8::from_str_radix(&trimmed[1..3], 16),
            u8::from_str_radix(&trimmed[3..5], 16),
            u8::from_str_radix(&trimmed[5..7], 16),
        ) {
            return (
                slint::Color::from_rgb_u8(r, g, b),
                slint::Color::from_argb_u8(0x28, r, g, b),
                trimmed.to_ascii_lowercase(),
            );
        }
    }
    (
        slint::Color::from_rgb_u8(0x50, 0xfa, 0x7b),
        slint::Color::from_argb_u8(0x28, 0x50, 0xfa, 0x7b),
        "#50fa7b".into(),
    )
}

fn account_badge_colors(
    entry: &rz_hub::AccountEntry,
    index: usize,
) -> (slint::Color, slint::Color, String) {
    let hex = entry
        .color
        .as_deref()
        .unwrap_or_else(|| rz_hub::suggest_color(entry.platform, index));
    parse_badge_hex(hex)
}

/// Recarrega a lista de conversas respeitando a aba ativa: "" agrega todas
/// as contas (visão "Todas"), senão só a conta selecionada. Cada linha
/// carrega conta/plataforma para a pílula visual e o roteamento de clique.
fn reload_chats(app: &AppWindow, accounts: &Accounts, active_account: &str, filter: &str) {
    let entries = accounts.entries();
    let colors: std::collections::HashMap<String, (slint::Color, slint::Color)> = entries
        .iter()
        .enumerate()
        .map(|(i, e)| {
            let (fg, bg, _) = account_badge_colors(e, i);
            (e.id.clone(), (fg, bg))
        })
        .collect();
    let (chats, total_unread, has_more) =
        load_chats(accounts, active_account, filter, ui_chat_filter());
    app.set_chat_has_more(has_more);
    let model = VecModel::from_iter(chats.iter().map(|c| {
        let (avatar, has_avatar) = accounts
            .store(&c.account)
            .map(|st| avatar_image(&st, &c.jid))
            .unwrap_or_default();
        let is_group = c.jid.ends_with("@g.us")
            || c.jid.starts_with("tg:chat:")
            || c.jid.starts_with("tg:channel:");
        let (badge_color, badge_bg) = colors.get(&c.account).copied().unwrap_or_else(|| {
            let (fg, bg, _) = parse_badge_hex("#50fa7b");
            (fg, bg)
        });
        ChatItem {
            jid: SharedString::from(&*c.jid),
            account: SharedString::from(&*c.account),
            platform: SharedString::from(&*c.platform),
            account_label: SharedString::from(&*c.account_label),
            badge_color,
            badge_bg,
            name: SharedString::from(&*c.name),
            initial: SharedString::from(initial_of(&c.name)),
            preview: SharedString::from(&*c.preview),
            timestamp: SharedString::from(fmt_chat_ts(c.ts)),
            unread: c.unread,
            is_group,
            pinned: c.pinned,
            muted: c.muted,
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

/// Publica o modelo de abas de contas na sidebar: cada entrada com não
/// lidas reais (apenas conversas visíveis com `last_ts > 0`), cor e
/// configurações de privacidade próprias da conta.
fn reload_account_tabs(app: &AppWindow, accounts: &Accounts) {
    let states: std::collections::HashMap<String, rz_hub::AccountState> = accounts
        .hub
        .accounts_with_state()
        .into_iter()
        .map(|(e, st)| (e.id, st))
        .collect();
    let tabs = VecModel::from_iter(accounts.entries().into_iter().enumerate().map(|(i, e)| {
        let store_opt = accounts.store(&e.id);
        let unread = store_opt
            .as_ref()
            .and_then(|st| st.chats().ok())
            .map_or(0, |chats| {
                chats
                    .iter()
                    .filter(|(jid, _, _, u)| jid != "status@broadcast" && *u > 0)
                    .map(|(_, _, _, u)| *u as i32)
                    .fold(0i32, i32::saturating_add)
            });
        let acc_cfg = store_opt
            .as_ref()
            .map(|st| settings::AppSettings::load(st))
            .unwrap_or_default();
        let state = states.get(&e.id);
        let connected = matches!(state, Some(rz_hub::AccountState::Connected));
        let (badge_color, badge_bg, color_hex) = account_badge_colors(&e, i);
        let (profile_name, profile_phone, profile_about, profile_avatar, profile_has_avatar) =
            if e.platform == rz_hub::Platform::WhatsApp {
                let wa_jid = accounts
                    .wa(&e.id)
                    .and_then(|cl| cl.device().jid)
                    .map(|j| {
                        j.parse::<rz_client::Jid>()
                            .map(|p| p.to_non_ad().to_string())
                            .unwrap_or(j)
                    })
                    .unwrap_or_default();
                let name = store_opt
                    .as_ref()
                    .and_then(|st| st.kv_get("pushname").ok().flatten())
                    .and_then(|b| String::from_utf8(b).ok())
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| e.label.clone());
                let about = store_opt
                    .as_ref()
                    .and_then(|st| st.kv_get("my_about").ok().flatten())
                    .and_then(|b| String::from_utf8(b).ok())
                    .unwrap_or_default();
                let phone = if wa_jid.is_empty() {
                    String::new()
                } else {
                    store_opt
                        .as_ref()
                        .map_or_else(String::new, |st| resolve_phone_display(st, &wa_jid))
                };
                let (av, has_av) = if wa_jid.is_empty() {
                    (slint::Image::default(), false)
                } else {
                    store_opt
                        .as_ref()
                        .map(|st| avatar_image(st, &wa_jid))
                        .unwrap_or_default()
                };
                (name, phone, about, av, has_av)
            } else {
                let tg_phone = store_opt
                    .as_ref()
                    .and_then(|st| st.tg_session().ok().flatten())
                    .and_then(|s| s.user_id)
                    .filter(|&id| id > 0)
                    .map(|id| format!("Telegram ID {id}"))
                    .unwrap_or_default();
                (
                    e.label.clone(),
                    tg_phone,
                    String::new(),
                    slint::Image::default(),
                    false,
                )
            };
        AccountTabItem {
            id: SharedString::from(e.id.as_str()),
            label: SharedString::from(e.label.as_str()),
            platform: SharedString::from(match e.platform {
                rz_hub::Platform::WhatsApp => "whatsapp",
                rz_hub::Platform::Telegram => "telegram",
            }),
            unread,
            connected,
            state: SharedString::from(state.map_or("disconnected", rz_hub::AccountState::name)),
            is_default: accounts.default_id().as_deref() == Some(e.id.as_str()),
            badge_color,
            badge_bg,
            color_hex: SharedString::from(color_hex),
            send_read_receipts: acc_cfg.send_read_receipts,
            send_typing_indicator: acc_cfg.send_typing_indicator,
            show_delivery_status: acc_cfg.show_delivery_status,
            profile_initial: SharedString::from(initial_of(&profile_name)),
            profile_color_index: avatar_color_index(&e.id),
            profile_name: SharedString::from(profile_name),
            profile_phone: SharedString::from(profile_phone),
            profile_about: SharedString::from(profile_about),
            profile_avatar,
            profile_has_avatar,
        }
    }));
    let any_connected = states
        .values()
        .any(|st| matches!(st, rz_hub::AccountState::Connected));
    app.set_connected(any_connected);
    app.set_accounts(ModelRc::new(tabs));
}

/// Agrega o mapa remetente→emoji para exibição: emojis únicos, com
/// contador quando mais de uma pessoa usou o mesmo (estilo `WhatsApp`).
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

fn fmt_full_datetime(ts: i64) -> String {
    if ts <= 0 {
        return String::new();
    }
    let tm = local_tm(ts);
    format!(
        "{:02}/{:02}/{:04} {:02}:{:02}",
        tm.tm_mday,
        tm.tm_mon + 1,
        tm.tm_year + 1900,
        tm.tm_hour,
        tm.tm_min
    )
}

fn read_receipt_ts(store: &Store, kind: &str, msg_id: &str) -> Option<i64> {
    store
        .kv_get(&format!("rcpt:{kind}:{msg_id}"))
        .ok()
        .flatten()
        .and_then(|b| String::from_utf8(b).ok())
        .and_then(|s| s.trim().parse::<i64>().ok())
}

fn build_status_tooltip(store: &Store, m: &rz_store::StoredMessage) -> String {
    if !m.from_me {
        return String::new();
    }
    let mut lines = Vec::new();
    let sent_dt = fmt_full_datetime(m.ts);
    match m.status.as_str() {
        "failed" => lines.push("Falha ao enviar".to_string()),
        "pending" => lines.push("Enviando…".to_string()),
        _ => {
            if !sent_dt.is_empty() {
                lines.push(format!("Enviado em {sent_dt}"));
            }
        }
    }
    if matches!(m.status.as_str(), "delivered" | "read" | "played") {
        if let Some(dt) = read_receipt_ts(store, "delivered", &m.msg_id)
            .map(fmt_full_datetime)
            .filter(|s| !s.is_empty())
        {
            lines.push(format!("Entregue em {dt}"));
        } else {
            lines.push("Entregue".to_string());
        }
    }
    if matches!(m.status.as_str(), "read" | "played") {
        let key = if m.status == "played" {
            "played"
        } else {
            "read"
        };
        if let Some(dt) = read_receipt_ts(store, key, &m.msg_id)
            .or_else(|| read_receipt_ts(store, "read", &m.msg_id))
            .map(fmt_full_datetime)
            .filter(|s| !s.is_empty())
        {
            lines.push(format!("Lido em {dt}"));
        } else {
            lines.push("Lido".to_string());
        }
    }
    lines.join("\n")
}

/// Estado global de mensagens em transcrição no momento.
static TRANSCRIBING_MSGS: std::sync::LazyLock<std::sync::Mutex<std::collections::HashSet<String>>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashSet::new()));

type AnimSlotList = Vec<(usize, Arc<sticker_anim::AnimatedSticker>, usize)>;

/// Slots de figurinhas animadas visíveis no chat aberto: `(row_index, anim, last_frame_idx)`.
static ANIMATED_STICKER_SLOTS: std::sync::LazyLock<std::sync::Mutex<AnimSlotList>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(Vec::new()));

static ANIM_EPOCH: std::sync::LazyLock<std::time::Instant> =
    std::sync::LazyLock::new(std::time::Instant::now);

fn tick_animated_stickers(app: &AppWindow) {
    let mut guard = ANIMATED_STICKER_SLOTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if guard.is_empty() {
        return;
    }
    let elapsed_ms = ANIM_EPOCH.elapsed().as_millis() as u64;
    let model = app.get_messages();
    for (row_idx, anim, last_idx) in guard.iter_mut() {
        let Some(next_idx) = anim.frame_index_at(elapsed_ms) else {
            continue;
        };
        if next_idx == *last_idx {
            continue;
        }
        *last_idx = next_idx;
        if let Some(mut item) = model.row_data(*row_idx) {
            if item.kind == "sticker" {
                if let Some(img) = anim.image_for_frame(next_idx) {
                    item.media = img;
                    item.has_media = true;
                    model.set_row_data(*row_idx, item);
                }
            }
        }
    }
}

/// Rola a lista de mensagens até `msg_id` (quando presente no modelo atual).
fn scroll_to_message(app: &AppWindow, msg_id: &str) {
    let model = app.get_messages();
    for i in 0..model.row_count() {
        if let Some(item) = model.row_data(i) {
            if item.msg_id.as_str() == msg_id {
                app.set_scroll_to_msg_index(i as i32);
                app.set_scroll_to_msg_seq(app.get_scroll_to_msg_seq().wrapping_add(1));
                return;
            }
        }
    }
    app.set_scroll_to_msg_index(-1);
}

/// Resolve menções (`@5511...`, `@12345@lid`, `@username` ou `tg:mentions`) no
/// corpo da mensagem, substituindo identificadores numéricos por `@Nome` e
/// devolvendo a lista de links clicáveis para o perfil do usuário mencionado.
fn resolve_message_mentions(
    store: &Store,
    chat_jid: &str,
    msg_id: &str,
    raw_body: &str,
    raw_proto: Option<&[u8]>,
) -> (String, Vec<MentionItem>) {
    if raw_body.is_empty() {
        return (String::new(), Vec::new());
    }
    let mut text = raw_body.to_string();
    let mut links: Vec<MentionItem> = Vec::new();
    let mut seen_jids: std::collections::HashSet<String> = std::collections::HashSet::new();

    // 1. WhatsApp: ContextInfo.mentioned_jid vindo do protobuf cru
    if let Some(raw) = raw_proto {
        for jid in rz_client::extract_mentioned_jids(raw) {
            let clean_jid = jid.split_once('@').map_or_else(
                || jid.clone(),
                |(u, s)| format!("{}@{s}", u.split(':').next().unwrap_or(u)),
            );
            let user_part = clean_jid.split('@').next().unwrap_or("");
            if user_part.is_empty() {
                continue;
            }
            let display = resolve_mention_display_wa(store, &clean_jid, user_part);
            let at_raw = format!("@{user_part}");
            let at_name = format!("@{display}");
            if text.contains(&at_raw) {
                text = text.replace(&at_raw, &at_name);
            }
            if seen_jids.insert(clean_jid.clone()) {
                links.push(MentionItem {
                    label: SharedString::from(at_name.as_str()),
                    jid: SharedString::from(clean_jid.as_str()),
                });
            }
        }
    }

    // 2. Telegram: menções por user_id (messageEntityMentionName) salvas em kv
    if chat_jid.starts_with("tg:") {
        let key = format!("tg:mentions:{chat_jid}:{msg_id}");
        if let Ok(Some(bytes)) = store.kv_get(&key) {
            if let Ok(entries) = serde_json::from_slice::<Vec<(i32, i32, String)>>(&bytes) {
                for (_, _, peer_key) in entries {
                    let display = chat_display_name(store, &peer_key);
                    if seen_jids.insert(peer_key.clone()) {
                        links.push(MentionItem {
                            label: SharedString::from(format!("@{display}")),
                            jid: SharedString::from(peer_key.as_str()),
                        });
                    }
                }
            }
        }
    }

    // 3. Varredura de tokens `@...` no texto (cobre menções WA sem raw ou @username TG)
    for token in raw_body.split_whitespace() {
        let trimmed = token.trim_matches(|c: char| !c.is_alphanumeric() && c != '@' && c != '_');
        let Some(handle) = trimmed.strip_prefix('@') else {
            continue;
        };
        if handle.len() < 3 {
            continue;
        }
        if handle.chars().all(|c| c.is_ascii_digit()) && handle.len() >= 7 {
            let candidate_lid = format!("{handle}@lid");
            let candidate_pn = store.pn_for_lid(handle).ok().flatten().map_or_else(
                || format!("{handle}@s.whatsapp.net"),
                |pn| format!("{pn}@s.whatsapp.net"),
            );
            let target_jid = if store.pn_for_lid(handle).ok().flatten().is_some() {
                candidate_pn
            } else if store.chat_name(&candidate_lid).ok().flatten().is_some() {
                candidate_lid
            } else {
                format!("{handle}@s.whatsapp.net")
            };
            let display = resolve_mention_display_wa(store, &target_jid, handle);
            let at_raw = format!("@{handle}");
            let at_name = format!("@{display}");
            if text.contains(&at_raw) && display != handle {
                text = text.replace(&at_raw, &at_name);
            }
            if seen_jids.insert(target_jid.clone()) {
                links.push(MentionItem {
                    label: SharedString::from(at_name.as_str()),
                    jid: SharedString::from(target_jid.as_str()),
                });
            }
        } else if chat_jid.starts_with("tg:") {
            if let Ok(Some(peer)) = store.tg_resolve_peer(handle) {
                let display = peer
                    .display_name()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| handle.to_string());
                if seen_jids.insert(peer.peer_key.clone()) {
                    links.push(MentionItem {
                        label: SharedString::from(format!("@{display}")),
                        jid: SharedString::from(peer.peer_key.as_str()),
                    });
                }
            }
        }
    }

    (text, links)
}

fn resolve_mention_display_wa(store: &Store, jid: &str, user_part: &str) -> String {
    let pn = if jid.ends_with("@lid") {
        store.pn_for_lid(user_part).ok().flatten()
    } else {
        None
    };
    let lookup = pn.as_deref().unwrap_or(user_part);
    store
        .chat_name(&format!("{lookup}@s.whatsapp.net"))
        .ok()
        .flatten()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            store
                .chat_name(jid)
                .ok()
                .flatten()
                .filter(|s| !s.trim().is_empty())
        })
        .or_else(|| {
            store
                .pushname(lookup)
                .ok()
                .flatten()
                .filter(|s| !s.trim().is_empty())
        })
        .or_else(|| {
            store
                .pushname(user_part)
                .ok()
                .flatten()
                .filter(|s| !s.trim().is_empty())
        })
        .unwrap_or_else(|| {
            let phone = resolve_phone_display(store, jid);
            if phone.is_empty() {
                lookup.to_string()
            } else {
                phone
            }
        })
}

fn load_messages_into(app: &AppWindow, store: &Store, media_dir: &std::path::Path, chat_jid: &str) {
    app.set_scroll_to_msg_index(-1);
    ANIMATED_STICKER_SLOTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clear();
    let limit = MSG_PAGE_LIMIT
        .load(std::sync::atomic::Ordering::Relaxed)
        .max(35) as u32;
    let mut msgs = store
        .messages_for_chat(chat_jid, limit, None)
        .unwrap_or_default();
    app.set_chat_can_load_older(!msgs.is_empty());
    msgs.reverse(); // o banco vem em ordem decrescente

    // estatísticas e mídias recentes para o painel de perfil do contato/grupo
    let msg_count = msgs.len() as i32;
    let media_count = msgs
        .iter()
        .filter(|m| m.kind != "text" && m.kind != "revoked")
        .count() as i32;
    let recent_media: Vec<ProfileMediaItem> = msgs
        .iter()
        .rev()
        .filter(|m| m.kind == "image" || m.kind == "sticker")
        .filter_map(|m| {
            let p = m.media_path.as_deref()?;
            let thumb = load_cached_image(p, 128)?;
            Some(ProfileMediaItem {
                thumb,
                path: SharedString::from(p),
                caption: SharedString::from(m.body.as_deref().unwrap_or("")),
                kind: SharedString::from(m.kind.as_str()),
            })
        })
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
                .map_or((m.sender.as_str(), ""), |(u, s)| {
                    (u.split(':').next().unwrap_or(u), s)
                });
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
        } else if m.kind == "sticker" {
            match m.media_path.as_deref() {
                Some(p) if is_webp_path(p) => {
                    let png = std::path::Path::new(p).with_extension("png");
                    if png.exists() {
                        Some(png.to_string_lossy().into_owned())
                    } else {
                        Some(p.to_string())
                    }
                }
                Some(p) => Some(p.to_string()),
                None => None,
            }
        } else if m.kind == "image" {
            m.media_path.clone()
        } else if m.kind == "media" {
            m.media_path.as_deref().and_then(|p| {
                let ext = std::path::Path::new(p)
                    .extension()
                    .and_then(|e| e.to_str())
                    .unwrap_or("");
                if ext.eq_ignore_ascii_case("jpg")
                    || ext.eq_ignore_ascii_case("jpeg")
                    || ext.eq_ignore_ascii_case("png")
                    || ext.eq_ignore_ascii_case("gif")
                {
                    Some(p.to_string())
                } else if ext.eq_ignore_ascii_case("webp") {
                    let png = std::path::Path::new(p).with_extension("png");
                    png.exists().then(|| png.to_string_lossy().into_owned())
                } else {
                    None
                }
            })
        } else {
            None
        };
        let load_static_img = || {
            image_source
                .as_ref()
                .and_then(|p| load_cached_image(p, 480))
                .map(|img| (img, true))
                .unwrap_or_default()
        };
        let (media, has_media) = if m.kind == "sticker" {
            // Tenta primeiro decodificar sticker animado (.webp / .webm) e registrar no ticker;
            // para .webp estático, decodifica direto em Rust puro sem precisar de .png/ffmpeg.
            let anim_src = sticker_anim::find_animated_source(m.media_path.as_deref());
            anim_src.as_ref().map_or_else(load_static_img, |src| {
                sticker_anim::get_or_decode_animation(src).map_or_else(
                    || {
                        if src
                            .extension()
                            .and_then(|e| e.to_str())
                            .is_some_and(|e| e.eq_ignore_ascii_case("webp"))
                        {
                            sticker_anim::load_webp_image(src)
                                .map(|img| (img, true))
                                .unwrap_or_default()
                        } else {
                            load_static_img()
                        }
                    },
                    |anim| {
                        let elapsed = ANIM_EPOCH.elapsed().as_millis() as u64;
                        let init_idx = anim.frame_index_at(elapsed).unwrap_or(0);
                        let first = anim.image_for_frame(init_idx);
                        ANIMATED_STICKER_SLOTS
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .push((i, anim, init_idx));
                        first.map(|img| (img, true)).unwrap_or_default()
                    },
                )
            })
        } else {
            load_static_img()
        };
        let display_kind_label = if !has_media
            && (m.media_path.is_none()
                || (m.kind == "sticker" && m.media_path.as_deref().is_some_and(is_webp_path)))
            && (m.raw.is_some() || chat_jid.starts_with("tg:"))
        {
            match m.kind.as_str() {
                "sticker" => "Carregando figurinha…".to_string(),
                "image" => "Carregando imagem…".to_string(),
                "video" | "gif" => "Carregando vídeo…".to_string(),
                "audio" | "ptt" => "Carregando áudio…".to_string(),
                _ => kind_label(&m.kind).into_owned(),
            }
        } else {
            kind_label(&m.kind).into_owned()
        };
        let sticker_audio = if m.kind == "sticker" {
            sticker_anim::resolve_sticker_audio(media_dir, &m.msg_id, m.media_path.as_deref())
        } else {
            None
        };
        let has_audio = sticker_audio.is_some();
        let effective_media_path = sticker_audio
            .or_else(|| m.media_path.clone())
            .unwrap_or_default();
        let (audio_duration, waveform_vec) =
            if (m.kind == "audio" || m.kind == "ptt") && m.media_path.is_some() {
                let p = m.media_path.as_deref().unwrap_or("");
                let meta = media_io::probe_audio_meta(p);
                (meta.duration_label, meta.waveform)
            } else {
                (String::new(), Vec::new())
            };
        let transcript = if m.kind == "audio" || m.kind == "ptt" {
            store
                .get_transcription(chat_jid, &m.msg_id)
                .ok()
                .flatten()
                .unwrap_or_default()
        } else {
            String::new()
        };
        let transcribing = (m.kind == "audio" || m.kind == "ptt")
            && TRANSCRIBING_MSGS
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .contains(&m.msg_id);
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
        let (resolved_text, mention_links) = if m.kind == "revoked" {
            ("🚫 mensagem apagada".to_string(), Vec::new())
        } else {
            resolve_message_mentions(
                store,
                chat_jid,
                &m.msg_id,
                m.body.as_deref().unwrap_or(""),
                m.raw.as_deref(),
            )
        };
        MessageItem {
            msg_id: SharedString::from(&*m.msg_id),
            sender_name: SharedString::from(sender_display),
            quoted_text: SharedString::from(quoted_text),
            reaction: SharedString::from(aggregate_reactions(m.reactions.as_deref())),
            text: SharedString::from(resolved_text),
            timestamp: SharedString::from(fmt_time(m.ts)),
            from_me: m.from_me,
            kind: SharedString::from(&*m.kind),
            kind_label: SharedString::from(display_kind_label),
            status: SharedString::from(&*m.status),
            status_tooltip: SharedString::from(build_status_tooltip(store, m)),
            media,
            has_media,
            has_audio,
            media_path: SharedString::from(effective_media_path),
            date_label: SharedString::from(date_label),
            first_in_group,
            audio_duration: SharedString::from(audio_duration),
            waveform: ModelRc::new(VecModel::from(waveform_vec)),
            selected: false,
            contact_name: SharedString::from(contact_name),
            contact_phone: SharedString::from(contact_phone),
            is_search_match: false,
            transcript: SharedString::from(transcript),
            transcribing,
            mentions: ModelRc::new(VecModel::from(mention_links)),
        }
    }));
    app.set_messages(ModelRc::new(model));
}

fn build_contact_items(store: &Store, query: &str, limit: usize) -> ModelRc<ContactItem> {
    let (def_fg, def_bg, _) = parse_badge_hex("#50fa7b");
    let items: Vec<ContactItem> = store
        .search_contacts(query, limit)
        .unwrap_or_default()
        .into_iter()
        .map(|(jid, name)| {
            let phone = resolve_phone_display(store, &jid);
            ContactItem {
                account: SharedString::from(""),
                initial: SharedString::from(initial_of(&name)),
                color_index: avatar_color_index(&jid),
                jid: SharedString::from(jid),
                name: SharedString::from(name),
                phone: SharedString::from(phone),
                badge_1: SharedString::from(""),
                badge_1_color: def_fg,
                badge_1_bg: def_bg,
                badge_2: SharedString::from(""),
                badge_2_color: def_fg,
                badge_2_bg: def_bg,
                extra_accounts: 0,
                has_diff: false,
            }
        })
        .collect();
    ModelRc::new(VecModel::from(items))
}

/// Chave canônica de agrupamento de contato entre contas: dígitos do telefone
/// resolvido (ou parte do usuário do JID quando não há telefone).
fn contact_group_key(store: &Store, jid: &str) -> String {
    let phone = resolve_phone_display(store, jid);
    let digits: String = phone.chars().filter(char::is_ascii_digit).collect();
    if digits.len() >= 8 {
        return digits;
    }
    let user = jid.split('@').next().unwrap_or(jid);
    let user_digits: String = user.chars().filter(char::is_ascii_digit).collect();
    if user_digits.len() >= 8 {
        user_digits
    } else {
        jid.to_lowercase()
    }
}

/// Popula a seção "EM OUTRAS CONTAS" no painel de perfil quando o mesmo
/// contato (por telefone/usuário) existe em outra conta, destacando se o
/// nome salvo difere.
fn populate_profile_other_accounts(
    app: &AppWindow,
    accounts: &Accounts,
    current_account: &str,
    current_jid: &str,
    current_name: &str,
) {
    let Some(cur_store) = accounts.store(current_account) else {
        app.set_profile_other_accounts(ModelRc::new(VecModel::from(
            Vec::<ProfileAccountEntry>::new(),
        )));
        return;
    };
    let target_key = contact_group_key(&cur_store, current_jid);
    if target_key.is_empty() || current_jid.ends_with("@g.us") {
        app.set_profile_other_accounts(ModelRc::new(VecModel::from(
            Vec::<ProfileAccountEntry>::new(),
        )));
        return;
    }
    let mut others = Vec::new();
    for (idx, entry) in accounts.entries().into_iter().enumerate() {
        if entry.id == current_account {
            continue;
        }
        let Some(st) = accounts.store(&entry.id) else {
            continue;
        };
        let mut found_name: Option<String> = None;
        if let Ok(chats) = st.chats() {
            for (jid, name, _, _) in chats {
                if jid == "status@broadcast" || jid.ends_with("@g.us") {
                    continue;
                }
                if contact_group_key(&st, &jid) == target_key {
                    let disp = name
                        .filter(|s| !s.trim().is_empty())
                        .unwrap_or_else(|| chat_display_name(&st, &jid));
                    found_name = Some(disp);
                    break;
                }
            }
        }
        if found_name.is_none() && entry.platform == rz_hub::Platform::WhatsApp {
            if let Ok(contacts) = st.search_contacts(&target_key, 10) {
                if let Some((_, name)) = contacts
                    .into_iter()
                    .find(|(j, _)| contact_group_key(&st, j) == target_key)
                {
                    found_name = Some(name);
                }
            }
        }
        if let Some(saved_name) = found_name {
            let (badge_color, badge_bg, _) = account_badge_colors(&entry, idx);
            let differs = !saved_name.eq_ignore_ascii_case(current_name);
            others.push(ProfileAccountEntry {
                account_label: SharedString::from(entry.label.as_str()),
                platform: SharedString::from(match entry.platform {
                    rz_hub::Platform::WhatsApp => "whatsapp",
                    rz_hub::Platform::Telegram => "telegram",
                }),
                badge_color,
                badge_bg,
                saved_name: SharedString::from(saved_name),
                differs,
            });
        }
    }
    app.set_profile_other_accounts(ModelRc::new(VecModel::from(others)));
}

/// Busca global agregada: contatos (agrupados entre contas com badges e
/// indicação de nomes diferentes) e mensagens de todas as contas visíveis.
fn update_global_search_results(
    app: &AppWindow,
    accounts: &Accounts,
    active_account: &str,
    query: &str,
) {
    struct GroupedContact {
        primary_account: String,
        primary_jid: String,
        primary_name: String,
        phone: String,
        badges: Vec<(String, slint::Color, slint::Color)>,
        names: Vec<String>,
    }

    let q = query.trim();
    if q.is_empty() {
        app.set_search_contacts(ModelRc::new(VecModel::from(Vec::<ContactItem>::new())));
        app.set_search_messages(ModelRc::new(VecModel::from(Vec::<SearchMsgItem>::new())));
        return;
    }

    let mut grouped: Vec<(String, GroupedContact)> = Vec::new();
    let mut msgs: Vec<(i64, SearchMsgItem)> = Vec::new();
    let needle = q.to_lowercase();

    for (idx, entry) in accounts.entries().into_iter().enumerate() {
        if !active_account.is_empty() && entry.id != active_account {
            continue;
        }
        let Some(store) = accounts.store(&entry.id) else {
            continue;
        };
        let (badge_color, badge_bg, _) = account_badge_colors(&entry, idx);
        let plat_short = match entry.platform {
            rz_hub::Platform::WhatsApp => "WA",
            rz_hub::Platform::Telegram => "TG",
        };
        let badge_text = format!("{plat_short} · {}", entry.label);

        let mut acc_matches: Vec<(String, String)> = Vec::new();
        if entry.platform == rz_hub::Platform::WhatsApp {
            acc_matches.extend(store.search_contacts(q, 30).unwrap_or_default());
            // inclui contatos sincronizados no chats (mesmo com last_ts == 0)
            if let Ok(chats) = store.chats() {
                for (jid, name, _, _) in chats {
                    if jid == "status@broadcast" || jid.ends_with("@g.us") {
                        continue;
                    }
                    let disp = name
                        .filter(|s| !s.trim().is_empty())
                        .unwrap_or_else(|| chat_display_name(&store, &jid));
                    let phone = resolve_phone_display(&store, &jid);
                    let digits: String = phone.chars().filter(char::is_ascii_digit).collect();
                    if (disp.to_lowercase().contains(&needle)
                        || jid.to_lowercase().contains(&needle)
                        || phone.to_lowercase().contains(&needle)
                        || digits.contains(&needle))
                        && !acc_matches.iter().any(|(j, _)| j == &jid)
                    {
                        acc_matches.push((jid, disp));
                    }
                }
            }
        } else if let Ok(chats) = store.chats() {
            for (jid, name, _, _) in chats {
                let disp = name
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| chat_display_name(&store, &jid));
                if disp.to_lowercase().contains(&needle) || jid.to_lowercase().contains(&needle) {
                    acc_matches.push((jid, disp));
                }
            }
        }

        for (jid, name) in acc_matches {
            let gkey = contact_group_key(&store, &jid);
            let phone = resolve_phone_display(&store, &jid);
            if let Some((_, existing_c)) = grouped.iter_mut().find(|(k, _)| k == &gkey) {
                if !existing_c.badges.iter().any(|(b, _, _)| b == &badge_text) {
                    existing_c
                        .badges
                        .push((badge_text.clone(), badge_color, badge_bg));
                }
                if !existing_c
                    .names
                    .iter()
                    .any(|n| n.eq_ignore_ascii_case(&name))
                {
                    existing_c.names.push(name);
                }
            } else {
                grouped.push((
                    gkey,
                    GroupedContact {
                        primary_account: entry.id.clone(),
                        primary_jid: jid,
                        primary_name: name.clone(),
                        phone,
                        badges: vec![(badge_text.clone(), badge_color, badge_bg)],
                        names: vec![name],
                    },
                ));
            }
        }

        if q.chars().count() >= 2 {
            let platform = match entry.platform {
                rz_hub::Platform::WhatsApp => "whatsapp",
                rz_hub::Platform::Telegram => "telegram",
            };
            msgs.extend(
                store
                    .search_messages(q, 25)
                    .unwrap_or_default()
                    .into_iter()
                    .map(|m| {
                        let ts = m.ts;
                        let cname = chat_display_name(&store, &m.chat_jid);
                        let snippet: String = preview_text(&m.kind, m.body.as_deref())
                            .chars()
                            .take(70)
                            .collect();
                        (
                            ts,
                            SearchMsgItem {
                                chat_jid: SharedString::from(m.chat_jid),
                                account: SharedString::from(entry.id.as_str()),
                                platform: SharedString::from(platform),
                                account_label: SharedString::from(entry.label.as_str()),
                                chat_name: SharedString::from(cname),
                                msg_id: SharedString::from(m.msg_id),
                                snippet: SharedString::from(snippet),
                                timestamp: SharedString::from(fmt_chat_ts(ts)),
                            },
                        )
                    }),
            );
        }
    }

    let (def_fg, def_bg, _) = parse_badge_hex("#50fa7b");
    let contacts: Vec<ContactItem> = grouped
        .into_iter()
        .take(30)
        .map(|(_, c)| {
            let (b1, b1c, b1bg) = c
                .badges
                .first()
                .cloned()
                .unwrap_or_else(|| (String::new(), def_fg, def_bg));
            let (b2, b2c, b2bg) = c
                .badges
                .get(1)
                .cloned()
                .unwrap_or_else(|| (String::new(), def_fg, def_bg));
            let extra = c.badges.len().saturating_sub(2) as i32;
            ContactItem {
                account: SharedString::from(c.primary_account),
                initial: SharedString::from(initial_of(&c.primary_name)),
                color_index: avatar_color_index(&c.primary_jid),
                jid: SharedString::from(c.primary_jid),
                name: SharedString::from(c.primary_name),
                phone: SharedString::from(c.phone),
                badge_1: SharedString::from(b1),
                badge_1_color: b1c,
                badge_1_bg: b1bg,
                badge_2: SharedString::from(b2),
                badge_2_color: b2c,
                badge_2_bg: b2bg,
                extra_accounts: extra,
                has_diff: c.names.len() > 1,
            }
        })
        .collect();

    // os mais recentes primeiro, independente da conta de origem
    msgs.sort_by_key(|(ts, _)| std::cmp::Reverse(*ts));
    let msgs: Vec<SearchMsgItem> = msgs.into_iter().map(|(_, m)| m).collect();
    app.set_search_contacts(ModelRc::new(VecModel::from(contacts)));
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
/// Download unificado: delega ao backend da conta — whatsapp usa o raw
/// protobuf guardado, telegram baixa pelo upload.getFile da nuvem.
async fn ensure_local_media_backend(
    backend: &AccountBackend,
    store: &Store,
    msg_id: &str,
    current_path: &str,
) -> Result<String, String> {
    if backend.as_telegram().is_some() {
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
        let downloaded = backend
            .download_media(&stored.chat_jid, msg_id)
            .await
            .map_err(|e| e.to_string())?;
        let _ = store.message_set_media_path(msg_id, &downloaded);
        return Ok(downloaded);
    }
    let Some(client) = backend.as_whatsapp() else {
        return Err("backend indisponível".into());
    };
    ensure_local_media(client, store, msg_id, current_path).await
}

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

#[derive(Default)]
struct AiPanelSession {
    request_id: u64,
    abort_handle: Option<tokio::task::AbortHandle>,
    provider: Option<String>,
    model: Option<String>,
    chat_context: String,
    turns: Vec<ai::AiTurn>,
    last_prompt: String,
    use_context: bool,
    last_text: String,
    last_image_path: Option<PathBuf>,
    is_image_mode: bool,
}

impl AiPanelSession {
    fn begin_request(&mut self) -> u64 {
        if let Some(h) = self.abort_handle.take() {
            h.abort();
        }
        self.request_id = self.request_id.wrapping_add(1);
        self.request_id
    }

    fn cancel_request(&mut self) {
        if let Some(h) = self.abort_handle.take() {
            h.abort();
        }
        self.request_id = self.request_id.wrapping_add(1);
    }
}

enum AiUiEvent {
    Loading {
        req_id: u64,
        label: String,
        open_inline_panel: bool,
    },
    TextReady {
        req_id: u64,
        label: String,
        text: String,
        warning: Option<String>,
        open_inline_panel: bool,
    },
    ImageReady {
        req_id: u64,
        label: String,
        path: PathBuf,
        open_inline_panel: bool,
    },
    Error {
        req_id: u64,
        message: String,
        open_inline_panel: bool,
    },
    ModelsLoaded {
        text_models: Vec<ai::AiModelInfo>,
        image_models: Vec<ai::AiModelInfo>,
        status: String,
    },
    TestConnResult {
        ok: bool,
        message: String,
    },
    RefreshScheduler,
}

/// Constrói um contexto rico e limitado em caracteres das mensagens recentes de uma conversa,
/// incluindo transcrições de áudio, marcadores de mídia e trechos de respostas.
fn build_chat_context_for_ai(store: &Store, chat_jid: &str, limit: u32) -> String {
    const MAX_CONTEXT_CHARS: usize = 14_000;
    let mut msgs = store
        .messages_for_chat(chat_jid, limit, None)
        .unwrap_or_default();
    msgs.reverse();
    let chat_name = chat_display_name(store, chat_jid);
    let header = format!("Conversa: {chat_name} ({chat_jid})");
    let mut entries = Vec::with_capacity(msgs.len());
    for m in msgs {
        let mut content = m.body.as_deref().map_or("", str::trim).to_string();
        // Inclui transcrição salva para áudios/PTT
        if matches!(m.kind.as_str(), "audio" | "ptt") {
            if let Ok(Some(tr)) = store.get_transcription(chat_jid, &m.msg_id) {
                let tr_t = tr.trim();
                if !tr_t.is_empty() {
                    content = format!("[Áudio transcrito]: {tr_t}");
                }
            }
        }
        if content.is_empty() {
            content = match m.kind.as_str() {
                "image" => "[Imagem]".into(),
                "video" => "[Vídeo]".into(),
                "audio" | "ptt" => "[Áudio]".into(),
                "document" => "[Documento]".into(),
                "sticker" => "[Figurinha]".into(),
                _ => continue,
            };
        }
        let who = if m.from_me {
            "Você".to_string()
        } else {
            let (user_part, server) = m
                .sender
                .split_once('@')
                .map_or((m.sender.as_str(), ""), |(u, s)| {
                    (u.split(':').next().unwrap_or(u), s)
                });
            let pn_opt = if server == "lid" {
                store.pn_for_lid(user_part).ok().flatten()
            } else {
                None
            };
            let lookup = pn_opt.as_deref().unwrap_or(user_part);
            store
                .pushname(lookup)
                .ok()
                .flatten()
                .filter(|s| !s.trim().is_empty())
                .or_else(|| {
                    store
                        .pushname(user_part)
                        .ok()
                        .flatten()
                        .filter(|s| !s.trim().is_empty())
                })
                .unwrap_or_else(|| lookup.to_string())
        };
        let ts_s = scheduler::format_local_ts(m.ts);
        let quote_prefix = m
            .quoted_body
            .as_deref()
            .map(str::trim)
            .filter(|q| !q.is_empty())
            .map(|q| {
                let short: String = q.chars().take(60).collect();
                format!("(respondendo a \"{short}\") ")
            })
            .unwrap_or_default();
        entries.push(format!("[{ts_s}] {who}: {quote_prefix}{content}"));
    }
    // Mantém as mensagens mais recentes dentro do orçamento de caracteres
    let mut kept = Vec::new();
    let mut used = header.len();
    for line in entries.into_iter().rev() {
        let add = line.len() + 1;
        if used + add > MAX_CONTEXT_CHARS {
            break;
        }
        used += add;
        kept.push(line);
    }
    kept.reverse();
    let mut out = Vec::with_capacity(kept.len() + 1);
    out.push(header);
    out.extend(kept);
    out.join("\n")
}

type OutgoingTextTx = tokio::sync::mpsc::Sender<(String, String, String, Option<(String, String)>)>;

#[allow(clippy::too_many_arguments)]
fn dispatch_ai_payload_to_chat(
    accounts: &Arc<Accounts>,
    send_tx: &OutgoingTextTx,
    rt: &tokio::runtime::Handle,
    notice_tx: &std_mpsc::Sender<String>,
    account: String,
    jid: String,
    img_path: Option<PathBuf>,
    text: String,
) {
    if let Some(path) = img_path {
        let backend = accounts.backend(&account);
        let notice = notice_tx.clone();
        rt.spawn(async move {
            let Ok(bytes) = tokio::fs::read(&path).await else {
                let _ = notice.send("toast:Imagem gerada não encontrada em disco".to_string());
                return;
            };
            if let Some(b) = backend {
                match b
                    .send_media(
                        &jid,
                        rz_hub::MediaKind::Image,
                        &bytes,
                        &text,
                        "image/png",
                        "ai_image.png",
                    )
                    .await
                {
                    Ok(_) => {
                        let _ = notice.send("reload-chat".to_string());
                        let _ = notice.send("toast:Imagem gerada enviada".to_string());
                    }
                    Err(e) => {
                        let _ = notice.send(format!("toast:Falha ao enviar imagem: {e}"));
                    }
                }
            }
        });
    } else if !text.trim().is_empty() {
        let _ = send_tx.try_send((account, jid, text, None));
    }
}

fn load_media_gallery_into(
    app: &AppWindow,
    store: &Store,
    chat_jid: &str,
    kind_filter: &str,
    query: &str,
) {
    let kind_opt = if kind_filter.trim().is_empty() {
        None
    } else {
        Some(kind_filter.trim())
    };
    let q_opt = if query.trim().is_empty() {
        None
    } else {
        Some(query.trim())
    };
    let rows = store
        .chat_media_messages(chat_jid, kind_opt, q_opt, 120, 0)
        .unwrap_or_default();
    let items: Vec<GalleryMediaItem> = rows
        .into_iter()
        .map(|m| {
            let path = m.media_path.unwrap_or_default();
            let (thumb, has_thumb) =
                if !path.is_empty() && matches!(m.kind.as_str(), "image" | "sticker") {
                    load_cached_image(&path, 160)
                        .map_or_else(|| (slint::Image::default(), false), |im| (im, true))
                } else {
                    (slint::Image::default(), false)
                };
            GalleryMediaItem {
                msg_id: SharedString::from(m.msg_id),
                kind: SharedString::from(m.kind),
                caption: SharedString::from(m.body.unwrap_or_default()),
                date_label: SharedString::from(scheduler::format_local_ts(m.ts)),
                path: SharedString::from(path),
                thumb,
                has_thumb,
            }
        })
        .collect();
    app.set_media_gallery_items(ModelRc::new(VecModel::from(items)));
}

fn reload_scheduled_msgs_ui(app: &AppWindow, store: &Store) {
    let rows = store.scheduled_messages_list(None).unwrap_or_default();
    let items: Vec<ScheduledMsgItem> = rows
        .into_iter()
        .map(|m| ScheduledMsgItem {
            id: m.id as i32,
            chat_name: SharedString::from(chat_display_name(store, &m.chat_jid)),
            body: SharedString::from(m.body),
            send_at_label: SharedString::from(scheduler::format_local_ts(m.send_at)),
            status: SharedString::from(m.status),
        })
        .collect();
    app.set_sched_msg_items(ModelRc::new(VecModel::from(items)));
}

fn reload_scheduled_jobs_ui(app: &AppWindow, store: &Store) {
    let rows = store.scheduled_jobs_list().unwrap_or_default();
    let items: Vec<ScheduledJobItem> = rows
        .into_iter()
        .map(|j| {
            let read_label = if j.read_chats.is_empty() {
                "nenhum".into()
            } else {
                j.read_chats
                    .iter()
                    .map(|c| chat_display_name(store, c))
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            let write_label = if j.write_chats.is_empty() {
                "nenhum".into()
            } else {
                j.write_chats
                    .iter()
                    .map(|c| chat_display_name(store, c))
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            ScheduledJobItem {
                id: j.id as i32,
                name: SharedString::from(j.name),
                schedule: SharedString::from(j.schedule),
                prompt: SharedString::from(j.prompt),
                read_label: SharedString::from(read_label),
                write_label: SharedString::from(write_label),
                next_run_label: SharedString::from(scheduler::format_local_ts(j.next_run_ts)),
                last_status: SharedString::from(j.last_status),
                enabled: j.enabled,
            }
        })
        .collect();
    app.set_scheduler_jobs(ModelRc::new(VecModel::from(items)));
}

async fn execute_scheduled_job(
    accounts: &Arc<Accounts>,
    account_id: &str,
    store: &Store,
    ai_cfg: &ai::AiConfig,
    job: &rz_store::ScheduledJob,
    notice_tx: &std_mpsc::Sender<String>,
) {
    let now = now_ts();
    let next_run = now + job.interval_secs.max(60);
    // Lê EXCLUSIVAMENTE os chats permitidos em job.read_chats
    let mut ctx_parts = Vec::new();
    for rchat in &job.read_chats {
        ctx_parts.push(build_chat_context_for_ai(store, rchat, 40));
    }
    let full_ctx = ctx_parts.join("\n\n---\n\n");
    let prov = if job.provider.trim().is_empty() {
        None
    } else {
        Some(job.provider.as_str())
    };
    let model = if job.model.trim().is_empty() {
        None
    } else {
        Some(job.model.as_str())
    };
    let turns = vec![ai::AiTurn {
        role: "user".into(),
        content: job.prompt.clone(),
    }];
    match ai::chat_completion(ai_cfg, prov, model, &turns, &full_ctx).await {
        Ok(res) => {
            let mut sent = 0usize;
            let mut skipped_ro = 0usize;
            if let Some(backend) = accounts.backend(account_id) {
                for wchat in &job.write_chats {
                    // Nunca escreve em canais somente leitura mesmo se listados
                    if store.chat_is_read_only(wchat) {
                        skipped_ro += 1;
                        continue;
                    }
                    if backend.send_text(wchat, &res.text).await.is_ok() {
                        sent += 1;
                    }
                }
            }
            if sent > 0 {
                let _ = notice_tx.send("reload-chat".to_string());
            }
            let status = if skipped_ro > 0 {
                format!("enviado: {sent}, bloqueado (somente leitura): {skipped_ro}")
            } else {
                format!("ok ({sent} envio(s))")
            };
            let _ = store.scheduled_job_update_run(job.id, next_run, now, &status);
            let _ = notice_tx.send(format!(
                "toast:Scheduler '{}' concluído ({status})",
                job.name
            ));
        }
        Err(e) => {
            let _ = store.scheduled_job_update_run(job.id, next_run, now, &format!("erro: {e}"));
            let _ = notice_tx.send(format!("toast:Scheduler '{}' falhou: {e}", job.name));
        }
    }
}

#[cfg(test)]
mod tests {
    // testes podem panicar — unwrap/expect são a forma idiomática de falhar
    #![allow(clippy::unwrap_used, clippy::expect_used)]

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
    fn resolve_mencoes_wa_e_telegram() {
        let store = Store::open_memory().expect("store");
        store
            .upsert_chat("5511999998888@s.whatsapp.net", Some("Maria Silva"), 100)
            .expect("chat");
        let (txt, links) = resolve_message_mentions(
            &store,
            "120363000000@g.us",
            "m1",
            "Oi @5511999998888, tudo bem?",
            None,
        );
        assert_eq!(txt, "Oi @Maria Silva, tudo bem?");
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].label.as_str(), "@Maria Silva");
        assert_eq!(links[0].jid.as_str(), "5511999998888@s.whatsapp.net");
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
