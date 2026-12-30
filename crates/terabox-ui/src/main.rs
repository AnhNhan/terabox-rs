//! terabox-ui — the desktop face of terabox-rs, on Dioxus Native (Blitz).
//!
//! Presentation only: every capability is a `terabox_core::ops` call, the same one the CLI
//! and `--json` bind to. This file owns the window, the bundled fonts, the boot sequence,
//! and the rail; the views own their drafts; `state` owns the shared signals.

#![cfg_attr(all(not(test), target_os = "windows"), windows_subsystem = "windows")]

mod exif;
mod fmt;
mod instance;
mod link;
mod modals;
mod opsx;
mod prefs;
mod state;
mod thumbs;
mod ui;
mod views;

#[cfg(test)]
mod e2e_tests;

use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use base64::Engine;
use dioxus_native::prelude::*;
use dioxus_native::use_window_event;
use dioxus_native::winit::event::{ButtonSource, ElementState, MouseButton, WindowEvent};
use dioxus_native::winit::keyboard::{Key as WKey, NamedKey as WNamedKey};
use terabox_core::cache::ListingCache;
use terabox_core::config::Paths;
use terabox_core::ops::Ops;

use state::{App, Modal, View};
use ui::{Bar, BrandMark, Btn, Icon, Spinner};

static WIRE_DUMP_PATH: OnceLock<Option<PathBuf>> = OnceLock::new();

pub(crate) fn wire_dump_path() -> Option<PathBuf> {
    WIRE_DUMP_PATH.get().cloned().flatten()
}

/// Parse `--wire-dump [PATH]` / `--wire-dump=PATH` from argv, returning `(explicit_path, rest)`.
fn extract_wire_dump_arg(args: &[String]) -> (Option<Option<PathBuf>>, Vec<String>) {
    let mut explicit: Option<Option<PathBuf>> = None;
    let mut rest = Vec::with_capacity(args.len());
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        if a == "--wire-dump" {
            if let Some(next) = args.get(i + 1)
                && !next.starts_with('-')
                && !next.starts_with("terabox://")
                && !next.starts_with("http://")
                && !next.starts_with("https://")
            {
                explicit = Some(Some(PathBuf::from(next)));
                i += 2;
                continue;
            }
            explicit = Some(None);
            i += 1;
            continue;
        }
        if let Some(val) = a.strip_prefix("--wire-dump=") {
            explicit = Some((!val.is_empty()).then(|| PathBuf::from(val)));
            i += 1;
            continue;
        }
        rest.push(a.clone());
        i += 1;
    }
    (explicit, rest)
}

fn resolve_wire_dump_path(explicit: Option<Option<PathBuf>>) -> Option<PathBuf> {
    if let Some(path_opt) = explicit {
        return path_opt.or_else(prefs::default_wire_dump_path);
    }
    if let Ok(env_val) = std::env::var("TERABOX_WIRE_DUMP") {
        let trimmed = env_val.trim();
        if !trimmed.is_empty() && trimmed != "0" && !trimmed.eq_ignore_ascii_case("false") {
            if trimmed == "1" || trimmed.eq_ignore_ascii_case("true") {
                return prefs::default_wire_dump_path();
            }
            return Some(PathBuf::from(trimmed));
        }
    }
    if prefs::load().wire_dump {
        return prefs::default_wire_dump_path();
    }
    None
}

fn main() {
    // Logs are opt-in, like the CLI's: RUST_LOG unset means silence.
    if std::env::var_os("RUST_LOG").is_some() {
        tracing_subscriber::fmt()
            .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
            .with_writer(std::io::stderr)
            .init();
    }

    let window = dioxus_native::WindowAttributes::default()
        // The name the launcher entry carries too: the desktop entry renames the app without the
        // crate, the binary or the `terabox` wordmark the window itself prints changing.
        .with_title("Tera RS")
        .with_surface_size(dioxus_native::LogicalSize::new(1280.0, 820.0))
        .with_min_surface_size(dioxus_native::LogicalSize::new(980.0, 620.0));
    #[cfg(target_os = "linux")]
    let window = {
        // Match the installed `terabox-ui.desktop` entry so Wayland docks/panels (app_id) and X11
        // panels (WM_CLASS) resolve the app icon even when the compositor lacks
        // `xdg_toplevel_icon_manager_v1`.
        if std::env::var_os("WAYLAND_DISPLAY").is_some() {
            let wayland =
                dioxus_native::winit::platform::wayland::WindowAttributesWayland::default()
                    .with_name("terabox-ui", "");
            window.with_platform_attributes(Box::new(wayland))
        } else {
            let x11 = dioxus_native::winit::platform::x11::WindowAttributesX11::default()
                .with_name("terabox-ui", "terabox-ui");
            window.with_platform_attributes(Box::new(x11))
        }
    };
    // Clear to the app's own ink so the first frame is not a white flash.
    let cfg = dioxus_native::Config::new()
        .with_base_color(dioxus_native::Color::from_rgba8(11, 14, 20, 255));

    // The renderer is built without its `net` feature (blitz-net would pull OpenSSL into a
    // rustls-only project), so the tokio runtime core's reqwest and timers need is ours.
    // Entering it here puts every dioxus task — polled on this thread — inside the context.
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    let _guard = rt.enter();

    // One window per desktop. A second start writes its arguments to the socket the first one is
    // holding and leaves without drawing: two processes would mean two windows, two sessions, and
    // two queues of the same transfer. Nothing here can fail the launch — a hand-off that cannot
    // start is a convenience missing, not a window missing.
    let raw_args: Vec<String> = std::env::args().skip(1).collect();
    let (explicit_dump, args) = extract_wire_dump_arg(&raw_args);
    let dump_path = resolve_wire_dump_path(explicit_dump);
    let _ = WIRE_DUMP_PATH.set(dump_path.clone());
    if let Some(ref p) = dump_path {
        prefs::append_ui_args_dump(p, "launch", &raw_args);
    }
    match Paths::resolve() {
        Ok(paths) => {
            // The state directory is the socket's home, and on a first run it does not exist yet;
            // the boot task below creates it too, so a failure here is only a missing hand-off.
            let _ = paths.create_all();
            match instance::claim(&paths, &args) {
                instance::Claim::Primary(incoming) => instance::stage(incoming),
                instance::Claim::Forwarded => return,
                instance::Claim::Unsupported => {}
            }
        }
        Err(e) => tracing::debug!("{e}: starting without a hand-off socket"),
    }

    dioxus_native::launch_cfg(app, vec![], vec![Box::new(window), Box::new(cfg)]);
}

/// The bundled faces, embedded as data URIs so the app carries its typography instead of
/// hoping the system has it. Blitz decodes woff2 and registers the families; system fonts
/// remain the fallback for anything the subsets do not cover.
fn build_css() -> String {
    let fonts: [(&str, u32, &[u8]); 7] = [
        (
            "Space Grotesk",
            500,
            include_bytes!("../assets/fonts/space-grotesk-500.woff2"),
        ),
        (
            "Space Grotesk",
            700,
            include_bytes!("../assets/fonts/space-grotesk-700.woff2"),
        ),
        (
            "IBM Plex Sans",
            400,
            include_bytes!("../assets/fonts/ibm-plex-sans-400.woff2"),
        ),
        (
            "IBM Plex Sans",
            500,
            include_bytes!("../assets/fonts/ibm-plex-sans-500.woff2"),
        ),
        (
            "IBM Plex Sans",
            600,
            include_bytes!("../assets/fonts/ibm-plex-sans-600.woff2"),
        ),
        (
            "IBM Plex Mono",
            400,
            include_bytes!("../assets/fonts/ibm-plex-mono-400.woff2"),
        ),
        (
            "IBM Plex Mono",
            500,
            include_bytes!("../assets/fonts/ibm-plex-mono-500.woff2"),
        ),
    ];
    let mut css = String::new();
    for (family, weight, bytes) in fonts {
        css.push_str(&format!(
            "@font-face{{font-family:\"{family}\";font-style:normal;font-weight:{weight};src:url(data:font/woff2;base64,{}) format(\"woff2\");}}\n",
            base64::engine::general_purpose::STANDARD.encode(bytes)
        ));
    }
    css.push_str(include_str!("../assets/app.css"));
    css
}

pub(crate) fn window_scale_factor() -> f32 {
    use_hook(|| {
        try_consume_context::<Arc<dyn dioxus_native::winit::window::Window>>()
            .map(|w| w.scale_factor() as f32)
            .unwrap_or(1.0)
    })
}

pub(crate) type NativeWindow = Arc<dyn dioxus_native::winit::window::Window>;

pub(crate) fn current_window() -> Option<NativeWindow> {
    try_consume_context::<NativeWindow>()
}

pub(crate) fn set_window_fullscreen(win: Option<&NativeWindow>, enabled: bool) {
    if let Some(w) = win {
        let next = enabled.then_some(dioxus_native::winit::monitor::Fullscreen::Borderless(None));
        w.set_fullscreen(next);
    }
}

pub(crate) fn toggle_window_fullscreen(win: Option<&NativeWindow>) -> bool {
    if let Some(w) = win {
        let next = w.fullscreen().is_none();
        let mode = next.then_some(dioxus_native::winit::monitor::Fullscreen::Borderless(None));
        w.set_fullscreen(mode);
        next
    } else {
        false
    }
}

pub(crate) fn is_window_fullscreen(win: Option<&NativeWindow>) -> bool {
    win.is_some_and(|w| w.fullscreen().is_some())
}

pub(crate) fn handle_escape(app: &mut App) {
    app.modal.set(Modal::None);
}

pub(crate) fn handle_mouse_back(app: &mut App) {
    if matches!(*app.modal.peek(), Modal::Preview { .. }) {
        app.modal.set(Modal::None);
    } else if matches!(*app.modal.peek(), Modal::None) && *app.view.peek() == View::Drive {
        app.drive_back();
    }
}

pub(crate) fn handle_mouse_forward(app: &mut App) {
    if matches!(*app.modal.peek(), Modal::None) && *app.view.peek() == View::Drive {
        app.drive_forward();
    }
}

#[cfg(test)]
pub(crate) type RetrySlot = Arc<std::sync::Mutex<Option<Result<Arc<Ops>, String>>>>;

#[cfg(test)]
#[derive(Clone)]
pub(crate) struct TestBoot {
    pub ops: Option<Arc<Ops>>,
    pub boot_error: Option<String>,
    pub args: Vec<String>,
    pub retry_ops: RetrySlot,
    pub on_init: Option<std::rc::Rc<dyn Fn(App)>>,
}

pub(crate) fn use_app_state(raw_args: Vec<String>, auto_boot: bool) -> App {
    let ops = use_signal(|| None::<Arc<Ops>>);
    let boot_error = use_signal(|| None::<String>);
    let view = use_signal(|| View::Drive);
    let toasts = use_signal(Vec::<state::Toast>::new);
    let account = use_signal(state::AccountState::default);
    let transfers = use_signal(state::TransferState::default);
    let modal = use_signal(|| Modal::None);
    let drive_epoch = use_signal(|| 0u64);
    let drive_path = use_signal(|| "/".to_string());
    let drive_history = use_signal(|| (vec!["/".to_string()], 0usize));
    let inv_epoch = use_signal(|| 0u64);
    let trash_epoch = use_signal(|| 0u64);
    let share_epoch = use_signal(|| 0u64);
    let hidpi = window_scale_factor();
    let prefs0 = prefs::load();
    let init_scale = prefs0.scale.unwrap_or_else(|| prefs::default_scale(hidpi));
    let init_cache = prefs0.cache_listings;
    let scale = use_signal(move || init_scale);
    let cache_enabled = use_signal(move || init_cache);
    let prefs_sig = use_signal(move || prefs0);
    let cache = use_signal(|| None::<Arc<ListingCache>>);
    let thumbs = use_signal(std::collections::HashMap::<String, String>::new);
    let folder_thumbs = use_signal(std::collections::HashMap::<String, Vec<String>>::new);
    let os_fullscreen = use_signal(|| is_window_fullscreen(current_window().as_ref()));
    // The drive's forced-refresh flag, consumed by the listing resource: the Refresh action means
    // "ask the drive whatever the store holds", and nothing else may set it.
    let drive_force = use_signal(|| false);
    // The link handed in from outside the window, consumed by the Share view the same way. Created
    // with the other signals rather than inside the hook below: a hook registered only on the first
    // render shifts every hook index that follows it.
    let pending_link = use_signal(|| None::<String>);
    let pending_invoker = use_signal(|| None::<(String, String)>);
    // Boot once: build the progress channel, cancel-token map, and wire client once for the
    // lifetime of the window. Creating `(tx, rx)` or `cancel_tokens` outside `use_hook` would
    // replace them on every root re-render (including when boot finishes), leaving every child
    // component sending progress events into a dropped channel while `spawn_drain` listens on
    // the original receiver.
    let app = use_hook(move || {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let app = App {
            ops,
            boot_error,
            view,
            toasts,
            account,
            transfers,
            modal,
            drive_epoch,
            drive_path,
            drive_history,
            drive_force,
            inv_epoch,
            trash_epoch,
            share_epoch,
            pending_link,
            pending_invoker,
            scale,
            cache_enabled,
            prefs: prefs_sig,
            cache,
            cancel_tokens: Default::default(),
            thumbs,
            thumb_inflight: Default::default(),
            folder_thumbs,
            folder_thumb_inflight: Default::default(),
            recent_renames: Default::default(),
            os_fullscreen,
            tx,
        };
        if auto_boot {
            let boot = app.clone();
            spawn(boot_client(boot));
        }
        state::spawn_drain(app.clone(), rx);

        // The link this process was started with — the launcher's `%U` — and the queue of the links
        // it will be started with next. Read here rather than in a hook because a link has to be
        // waiting for the Share view before that view exists to be switched to.
        let mut boot_link = app.clone();
        let (_, filtered) = extract_wire_dump_arg(&raw_args);
        match link::from_args(&filtered) {
            Some(link::Argument::Share(path)) => boot_link.open_link(path),
            Some(link::Argument::Invoker { browser_id, seq }) => {
                boot_link.open_invoker(browser_id, seq);
            }
            Some(link::Argument::Unrecognized(token)) => boot_link.reject_link(token),
            None => {}
        }
        if auto_boot && let Some(incoming) = instance::take_incoming() {
            state::spawn_handoff(app.clone(), incoming);
        }
        app
    });
    provide_context(app.clone());
    app
}

fn app() -> Element {
    let raw: Vec<String> = std::env::args().skip(1).collect();
    let app = use_app_state(raw, true);

    // Escape closes whatever modal is open; mouse Back/Forward navigate Drive folder history.
    let win_evt = current_window();
    use_window_event({
        let mut app = app.clone();
        move |event, _| match event {
            WindowEvent::KeyboardInput { event: ke, .. }
                if ke.state == ElementState::Pressed
                    && ke.logical_key == WKey::Named(WNamedKey::Escape) =>
            {
                handle_escape(&mut app);
            }
            WindowEvent::KeyboardInput { event: ke, .. }
                if ke.state == ElementState::Pressed
                    && ke.logical_key == WKey::Named(WNamedKey::ArrowLeft) =>
            {
                app.preview_step(-1);
            }
            WindowEvent::KeyboardInput { event: ke, .. }
                if ke.state == ElementState::Pressed
                    && ke.logical_key == WKey::Named(WNamedKey::F11) =>
            {
                let next = toggle_window_fullscreen(win_evt.as_ref());
                app.os_fullscreen.set(next);
            }
            WindowEvent::KeyboardInput { event: ke, .. }
                if ke.state == ElementState::Pressed
                    && ke.logical_key == WKey::Named(WNamedKey::ArrowRight) =>
            {
                app.preview_step(1);
            }
            WindowEvent::PointerButton {
                state: ElementState::Pressed,
                button: ButtonSource::Mouse(MouseButton::Back),
                ..
            } => handle_mouse_back(&mut app),
            WindowEvent::PointerButton {
                state: ElementState::Pressed,
                button: ButtonSource::Mouse(MouseButton::Forward),
                ..
            } => handle_mouse_forward(&mut app),
            _ => {}
        }
    });

    rsx! { AppShell { include_fonts: true } }
}

#[component]
pub(crate) fn AppShell(include_fonts: bool) -> Element {
    let app = use_context::<App>();
    let css = use_hook(move || {
        if include_fonts {
            build_css()
        } else {
            include_str!("../assets/app.css").to_string()
        }
    });
    let root_px = 16.0 * (app.scale)();
    let ready = app.ops.read().is_some();
    let fatal = app.boot_error.read().clone();
    let current = *app.view.read();

    rsx! {
        style { {css.as_str()} }
        style { {format!("html {{ font-size: {root_px:.2}px; }}")} }
        document::Title { "Tera RS" }
        if let Some(err) = fatal {
            div { class: "boot",
                BrandMark { size: 88 }
                div { class: "boot-brand", "Tera RS" }
                div { class: "form-error u-max-w-480",
                    Icon { name: "alert", size: 16 }
                    span { "The client could not start: {err}" }
                }
                div { class: "boot-sub", "check the config directory and try again" }
                Btn { icon: Some("refresh"), onclick: move |_| retry_boot(&app), "Retry" }
            }
        } else if !ready {
            div { class: "boot",
                BrandMark { size: 88 }
                div { class: "boot-brand", "Tera RS" }
                Spinner { size: 22 }
                div { class: "boot-sub", "starting the wire client…" }
            }
        } else {
            div { class: "app",
                Rail {}
                div { class: "main",
                    match current {
                        View::Drive => rsx! { views::drive::DriveView {} },
                        View::Trash => rsx! { views::trash::TrashView {} },
                        View::Share => rsx! { views::share::ShareView {} },
                        View::Transfers => rsx! { views::transfers::TransfersView {} },
                        View::Accounts => rsx! { views::accounts::AccountsView {} },
                        View::Settings => rsx! { views::settings::SettingsView {} },
                    }
                }
                ui::Toasts {}
                modals::ModalHost {}
            }
        }
    }
}

/// The left rail: brand, the four views, a live dock while bytes move, and the account the
/// whole window is acting as.
#[component]
fn Rail() -> Element {
    let app = use_context::<App>();
    let current = *app.view.read();
    let account = app.account.read().clone();
    let st = app.transfers.read().clone();
    let active = st.active_slots();
    let running = !st.ops.is_empty();
    let badge_count = if active > 0 { active } else { st.ops.len() };
    let dock_title = if active > 0 {
        format!("{active} transferring")
    } else {
        "Preparing transfer…".to_string()
    };
    let received = st.global_received();
    let total = st.global_total_bytes();
    let frac = total
        .filter(|t| *t > 0)
        .map(|t| received as f64 / t as f64)
        .unwrap_or(0.0);
    let dock_rate = match st.global_eta_secs.map(fmt::eta) {
        Some(eta) => format!("{} · ETA {eta}", fmt::rate(st.global_speed)),
        None => fmt::rate(st.global_speed),
    };

    let status = account.status.clone();
    let mut app_chip = app.clone();
    let mut app_nav = app.clone();
    let mut app_dock = app.clone();

    rsx! {
        div { class: "rail",
            div { class: "brand",
                BrandMark { size: 48 }
                div { class: "brand-text",
                    div { class: "brand-name", "Tera RS" }
                    div { class: "brand-sub", "native client" }
                }
            }
            div { class: "nav",
                for (v, icon) in [
                    (View::Drive, "drive"),
                    (View::Trash, "trash"),
                    (View::Share, "link"),
                    (View::Transfers, "transfers"),
                    (View::Accounts, "user"),
                    (View::Settings, "sliders"),
                ] {
                    button {
                        class: "nav-item",
                        class: if current == v { "active" },
                        onclick: move |_| app_nav.view.set(v),
                        Icon { name: icon, size: 17 }
                        span { class: "nav-label", "{v.title()}" }
                        if v == View::Transfers && running {
                            span { class: "nav-badge", "{badge_count}" }
                        }
                    }
                }
            }
            div { class: "rail-spacer" }
            if running {
                div {
                    class: "dock",
                    onclick: move |_| app_dock.view.set(View::Transfers),
                    div { class: "dock-head",
                        span { class: "u-ink-accent", Spinner { size: 14 } }
                        span { class: "dock-title", "{dock_title}" }
                    }
                    Bar { frac, thin: true }
                    div { class: "dock-sub",
                        match total {
                            Some(t) => format!("{} / {}", fmt::bytes(received), fmt::bytes(t)),
                            None => fmt::bytes(received),
                        }
                    }
                    div { class: "dock-rate", "{dock_rate}" }
                }
            }
            button {
                class: "account-chip",
                onclick: move |_| app_chip.view.set(View::Accounts),
                if let Some(s) = &status {
                    div { class: "avatar", "{fmt::initial(&s.profile)}" }
                    div { class: "account-meta",
                        div { class: "account-email", "{s.profile}" }
                        div { class: "account-note",
                            if let Some(u) = &s.username {
                                "{u} · {s.tier}"
                            } else {
                                "{s.tier}"
                            }
                        }
                    }
                } else {
                    div { class: "avatar idle", Icon { name: "user", size: 15 } }
                    div { class: "account-meta",
                        div { class: "account-email", "Not signed in" }
                        div { class: "account-note", "sign in to browse your drive" }
                    }
                }
            }
            if let Some(s) = &status
                && let (Some(used), Some(total)) = (s.quota_used, s.quota_total)
            {
                div { class: "u-quota-pad",
                    div { class: "quota",
                        div { class: "quota-label",
                            span { "{fmt::bytes(used)}" }
                            span { "{fmt::bytes(total)}" }
                        }
                        Bar { frac: if total > 0 { used as f64 / total as f64 } else { 0.0 }, thin: true }
                    }
                }
            }
            div { class: "rail-foot", "v{env!(\"CARGO_PKG_VERSION\")} · unofficial" }
        }
    }
}

/// Initial boot and fatal-boot retry share one sequence so directories, cache policy,
/// cache handle, and errors stay consistent.
async fn boot_client(mut app: App) {
    let paths = match Paths::resolve().and_then(|p| {
        p.create_all()?;
        Ok(p)
    }) {
        Ok(p) => p,
        Err(e) => {
            app.boot_error.set(Some(e.to_string()));
            return;
        }
    };
    let dump_path = wire_dump_path();
    match Ops::new(paths, dump_path.as_deref()).await {
        Ok(o) => {
            // Persistence defaults on and the rail's toggle is the override: a stored
            // `false` turns the disk copy off and removes the file, exactly as the
            // keyring gate already refuses to write one at all. The store is `Ops`'
            // own, so the CLI's file, this toggle and every listing write are one
            // store rather than two that happen to share a path.
            let cache_on = prefs::load().cache_listings;
            o.cache().set_enabled(cache_on);
            app.cache.set(Some(o.cache()));
            let init_profile = o
                .auth_list()
                .ok()
                .and_then(|list| list.into_iter().find(|p| p.active).map(|p| p.profile))
                .unwrap_or_else(|| "default".to_string());
            app.reset_drive_for_profile(&init_profile);
            app.boot_error.set(None);
            app.ops.set(Some(Arc::new(o)));
            app.refresh_account();
            let pending = app.pending_invoker.peek().clone();
            if let Some((browser_id, seq)) = pending {
                app.pending_invoker.set(None);
                opsx::download_invoker(&app, browser_id, seq);
            }
        }
        Err(e) => app.boot_error.set(Some(e.to_string())),
    }
}

/// A fatal boot is worth a button, not just words: retry rebuilds the client in place.
fn retry_boot(app: &App) {
    #[cfg(test)]
    if let Some(boot) = try_consume_context::<TestBoot>()
        && let Some(res) = boot.retry_ops.lock().expect("retry_ops").take()
    {
        let mut app = app.clone();
        match res {
            Ok(o) => {
                o.cache().set_enabled(prefs::load().cache_listings);
                app.cache.set(Some(o.cache()));
                app.boot_error.set(None);
                app.ops.set(Some(o));
                app.refresh_account();
            }
            Err(e) => app.boot_error.set(Some(e)),
        }
        return;
    }
    spawn(boot_client(app.clone()));
}
