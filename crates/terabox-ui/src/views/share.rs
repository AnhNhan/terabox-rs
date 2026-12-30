//! Share-link intake and management: paste a link to read it anonymously, browse the tree,
//! or pull it down — and inspect or cancel share links created by the active account.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use dioxus_native::prelude::*;
use terabox_core::CancellationToken;
use terabox_core::error::TeraBoxError;
use terabox_core::ops::ShareListReport;
use terabox_core::share::{ShareEntry, ShareInfo, ShareTally};

use crate::fmt;
use crate::state::{App, Modal, View};
use crate::ui::{Btn, BtnKind, CopyBtn, Empty, Icon, IconBtn, SkeletonRows, Spinner, TextInput};

#[derive(Clone, Copy, PartialEq, Eq)]
enum ShareTab {
    Open,
    Mine,
}

#[derive(Clone)]
enum ShareLoad {
    Idle,
    Loading,
    Ready(ShareInfo),
    Error(String, Option<String>),
}

#[derive(Clone)]
enum MineLoad {
    Idle,
    Waiting,
    Ready(ShareListReport),
    Error(String, Option<String>, bool),
}

fn share_title(info: &ShareInfo) -> String {
    info.title
        .clone()
        .unwrap_or_else(|| match info.entries.first() {
            Some(first) if info.entries.len() > 1 => {
                format!("{} + {} more", first.name, info.entries.len() - 1)
            }
            Some(first) => first.name.clone(),
            None => "share".to_string(),
        })
}

#[component]
pub fn ShareView() -> Element {
    let app = use_context::<App>();
    let mut tab = use_signal(|| ShareTab::Open);
    let mut input = use_signal(String::new);
    let mut pwd = use_signal(String::new);
    // 0: no password field, 1: the link asked for one, 2: the one typed was refused.
    let mut pwd_state = use_signal(|| 0u8);
    let mut last_opened = use_signal(String::new);
    let mut paste_gen = use_signal(|| 0u64);
    let mut state = use_signal(|| ShareLoad::Idle);
    let expanded = use_signal(HashSet::<String>::new);
    let mut full_tally = use_signal(|| None::<ShareTally>);
    let mut counting = use_signal(|| false);
    let mut prefetch_cancel = use_signal(CancellationToken::new);
    let mut prefetch_rem = use_signal(|| None::<Arc<Mutex<Vec<String>>>>);
    let mut mine_loading = use_signal(|| false);
    use_drop(move || {
        prefetch_cancel.peek().cancel();
    });

    let app_open = app.clone();
    let open = move || {
        let link = input.peek().trim().to_string();
        if link.is_empty() {
            return;
        }
        let password = pwd.peek().trim().to_string();
        let password = (!password.is_empty()).then_some(password);
        let Some(ops) = app_open.ops() else { return };
        last_opened.set(link.clone());
        state.set(ShareLoad::Loading);
        full_tally.set(None);
        counting.set(false);
        let app = app_open.clone();
        spawn(async move {
            match ops
                .share_ls_with_password(&link, password.as_deref(), 200, 4, 80)
                .await
            {
                Ok(info) => state.set(ShareLoad::Ready(info)),
                Err(TeraBoxError::SharePasswordWrong) => {
                    // Not a failure: the link is protected. Ask for the password in place.
                    pwd_state.set(if password.is_some() { 2 } else { 1 });
                    state.set(ShareLoad::Idle);
                }
                Err(e) => {
                    state.set(ShareLoad::Error(
                        e.to_string(),
                        e.hint().map(str::to_string),
                    ));
                    app.fail(&e);
                }
            }
        });
    };

    // Pasting a link opens it. The wait collapses typing into one attempt and only a link the
    // parser accepts goes out; a link already opened is not asked for twice.
    {
        let open_paste = open.clone();
        use_effect(move || {
            let link = input.read().trim().to_string();
            let generation = *paste_gen.peek() + 1;
            paste_gen.set(generation);
            if link.is_empty() {
                pwd_state.set(0);
                return;
            }
            let mut open_later = open_paste.clone();
            spawn(async move {
                tokio::time::sleep(std::time::Duration::from_millis(450)).await;
                let current = *paste_gen.peek() == generation;
                let fresh = *last_opened.peek() != link;
                let idle = matches!(*state.peek(), ShareLoad::Idle);
                if current && fresh && idle && terabox_core::share::ShareRef::parse(&link).is_ok() {
                    pwd.set(String::new());
                    pwd_state.set(0);
                    open_later();
                }
            });
        });
        // Four digits complete the password: try it without another click.
        let mut open_pwd = open.clone();
        use_effect(move || {
            let typed = pwd.read().trim().len();
            if typed == 4 && *pwd_state.peek() != 0 && matches!(*state.peek(), ShareLoad::Idle) {
                open_pwd();
            }
        });
    }

    // A link the window did not type — the launcher's `%U`, or one a second activation handed
    // over — is read here, by the same ask the Open button makes. The effect waits for `ops`
    // (read, not peeked) because a hand-off can arrive before the client has booted, and dropping
    // the link on that early return would leave the launcher looking broken. The signal is
    // consumed as it is read: a re-render must not ask for the same share twice.
    {
        let ops_eff = app.ops;
        let mut pending_eff = app.pending_link;
        let mut input_eff = input;
        let mut open_seed = open.clone();
        use_effect(move || {
            let Some(link) = pending_eff.read().clone() else {
                return;
            };
            if ops_eff.read().is_none() {
                return;
            }
            pending_eff.set(None);
            tab.set(ShareTab::Open);
            input_eff.set(link);
            open_seed();
        });
    }

    // Load created shares only when the "My shares" tab is active, keeping anonymous link reads
    // completely free of authenticated calls.
    let share_epoch = app.share_epoch;
    let ops_mine = app.ops;
    let mine_res = use_resource(move || async move {
        let current_tab = tab();
        let _epoch = share_epoch();
        if current_tab != ShareTab::Mine {
            mine_loading.set(false);
            return MineLoad::Idle;
        }
        let Some(ops) = ops_mine() else {
            mine_loading.set(false);
            return MineLoad::Waiting;
        };
        mine_loading.set(true);
        let res = ops.share_list(None, 200).await;
        mine_loading.set(false);
        match res {
            Ok(report) => MineLoad::Ready(report),
            Err(e) => {
                let auth = matches!(
                    e,
                    TeraBoxError::AuthRequired
                        | TeraBoxError::NoActiveAccount(_)
                        | TeraBoxError::AuthExpired
                );
                MineLoad::Error(e.to_string(), e.hint().map(str::to_string), auth)
            }
        }
    });

    // Prefetch inline thumbnails for currently visible share entries (root rows plus expanded
    // folders), cancelling stale work on reset/unmount.
    {
        let app_pf = app.clone();
        use_effect(move || {
            let exp_guard = expanded.read();
            let state_guard = state.read();
            let ops_opt = app_pf.ops.read().clone();

            prefetch_cancel.peek().cancel();
            if let Some(prev_rem) = prefetch_rem.peek().as_ref() {
                let mut rem = prev_rem.lock().expect("remaining urls");
                let mut set = app_pf.thumb_inflight.lock().expect("thumb inflight");
                for u in rem.drain(..) {
                    set.remove(&u);
                }
            }
            let cancel = CancellationToken::new();
            prefetch_cancel.set(cancel.clone());
            prefetch_rem.set(None);

            let Some(ops) = ops_opt else {
                return;
            };
            let ShareLoad::Ready(info) = &*state_guard else {
                return;
            };

            let mut to_fetch = Vec::new();
            {
                let cached = app_pf.thumbs.peek();
                let mut inflight = app_pf.thumb_inflight.lock().expect("thumb inflight");
                collect_visible_thumbs(
                    &info.entries,
                    &exp_guard,
                    &cached,
                    &mut inflight,
                    &mut to_fetch,
                );
            }
            if to_fetch.is_empty() {
                return;
            }

            let mut app_thumbs = app_pf.clone();
            let total = to_fetch.len();
            let remaining_urls = Arc::new(Mutex::new(to_fetch.clone()));
            prefetch_rem.set(Some(remaining_urls.clone()));
            let cleanup_set = app_pf.thumb_inflight.clone();
            let cleanup_rem = remaining_urls.clone();
            spawn(async move {
                struct DropCleanup(Arc<Mutex<HashSet<String>>>, Arc<Mutex<Vec<String>>>);
                impl Drop for DropCleanup {
                    fn drop(&mut self) {
                        let mut set = self.0.lock().expect("thumb inflight");
                        for u in self.1.lock().expect("remaining urls").iter() {
                            set.remove(u);
                        }
                    }
                }
                let _guard = DropCleanup(cleanup_set, cleanup_rem);
                let sem = Arc::new(tokio::sync::Semaphore::new(6));
                let (tx, mut rx) =
                    tokio::sync::mpsc::unbounded_channel::<(String, Option<String>)>();
                for url in to_fetch {
                    let ops = ops.clone();
                    let sem = sem.clone();
                    let tx = tx.clone();
                    let cancel_task = cancel.clone();
                    tokio::spawn(async move {
                        if cancel_task.is_cancelled() {
                            return;
                        }
                        let _permit = tokio::select! {
                            _ = cancel_task.cancelled() => return,
                            p = sem.acquire() => p,
                        };
                        let uri = tokio::select! {
                            _ = cancel_task.cancelled() => return,
                            res = ops.fetch_thumbnail(&url) => res.ok(),
                        };
                        let _ = tx.send((url, uri));
                    });
                }
                drop(tx);
                let mut done = 0usize;
                let mut batch: Vec<(String, String)> = Vec::new();
                while let Some((url, uri)) = rx.recv().await {
                    done += 1;
                    if cancel.is_cancelled() {
                        continue;
                    }
                    app_thumbs
                        .thumb_inflight
                        .lock()
                        .expect("thumb inflight")
                        .remove(&url);
                    remaining_urls
                        .lock()
                        .expect("remaining urls")
                        .retain(|u| u != &url);
                    // Record empty string on failure so missing/expired URLs aren't retried forever.
                    batch.push((url, uri.unwrap_or_default()));
                    if (batch.len() >= 8 || done == total) && !batch.is_empty() {
                        let mut map = app_thumbs.thumbs.write();
                        for (u, data) in batch.drain(..) {
                            App::insert_thumb_map(&mut map, u, data);
                        }
                    }
                }
            });
        });
    }

    let current_tab = tab();
    let current = state.read().clone();
    let mine_current = mine_res.read().clone();
    let app_refresh_mine = app.clone();
    let ready_actions: Option<(String, String)> = match (&current_tab, &current) {
        (ShareTab::Open, ShareLoad::Ready(info)) => {
            Some((share_title(info), link_with_pwd(&input.peek(), &pwd.peek())))
        }
        _ => None,
    };

    rsx! {
        div { class: "view-head",
            div { class: "view-title", "Shares" }
            div { class: "segmented",
                button {
                    class: "seg",
                    class: if current_tab == ShareTab::Open { "on" },
                    onclick: move |_| tab.set(ShareTab::Open),
                    "Open link"
                }
                button {
                    class: "seg",
                    class: if current_tab == ShareTab::Mine { "on" },
                    onclick: move |_| tab.set(ShareTab::Mine),
                    "My shares"
                }
            }
            div { class: "head-actions",
                if let Some((title_act, link_act)) = ready_actions {
                    {
                        let mut app_dl = app.clone();
                        let mut app_save = app.clone();
                        let link_dl = link_act.clone();
                        let link_save = link_act;
                        let title_save = title_act;
                        rsx! {
                            Btn {
                                kind: BtnKind::Ghost,
                                small: true,
                                icon: Some("chevron-left"),
                                onclick: move |_| {
                                    state.set(ShareLoad::Idle);
                                    input.set(String::new());
                                    pwd.set(String::new());
                                    pwd_state.set(0);
                                    last_opened.set(String::new());
                                    full_tally.set(None);
                                    counting.set(false);
                                },
                                "Another link"
                            }
                            Btn {
                                icon: Some("folder"),
                                onclick: move |_| {
                                    app_save.modal.set(Modal::ShareSave {
                                        title: title_save.clone(),
                                        link: link_save.clone(),
                                    });
                                },
                                "Save to Drive"
                            }
                            Btn {
                                kind: BtnKind::Primary,
                                icon: Some("download"),
                                onclick: move |_| {
                                    app_dl.modal.set(Modal::Download {
                                        title: "Download share".to_string(),
                                        source: link_dl.clone(),
                                        is_dir: true,
                                        is_share: true,
                                    });
                                },
                                "Download all"
                            }
                        }
                    }
                } else if current_tab == ShareTab::Mine {
                    Btn {
                        kind: BtnKind::Ghost,
                        small: true,
                        icon: Some("refresh"),
                        busy: mine_loading(),
                        onclick: move |_| app_refresh_mine.bump_shares(),
                        "Refresh"
                    }
                }
            }
        }
        if current_tab == ShareTab::Mine {
            div { class: "view-body",
                match mine_current {
                    None | Some(MineLoad::Idle | MineLoad::Waiting) => rsx! {
                        SkeletonRows { n: 6 }
                    },
                    Some(MineLoad::Error(msg, hint, auth)) => {
                        let mut app_err = app.clone();
                        let sub = match hint {
                            Some(h) => format!("{msg} — {h}"),
                            None => msg,
                        };
                        rsx! {
                            Empty {
                                icon: "alert",
                                title: "Couldn't load your shares".to_string(),
                                sub,
                                if auth {
                                    Btn {
                                        kind: BtnKind::Primary,
                                        icon: Some("user"),
                                        onclick: move |_| app_err.view.set(View::Accounts),
                                        "Sign in"
                                    }
                                } else {
                                    Btn {
                                        icon: Some("refresh"),
                                        onclick: move |_| app_err.bump_shares(),
                                        "Retry"
                                    }
                                }
                            }
                        }
                    }
                    Some(MineLoad::Ready(report)) if report.shares.is_empty() => rsx! {
                        Empty {
                            icon: "link",
                            title: "No share links yet".to_string(),
                            sub: "Select files or folders in Drive and click Share to create a link.".to_string(),
                        }
                    },
                    Some(MineLoad::Ready(report)) => {
                        rsx! {
                            div { class: "section-title",
                                "Created shares · {report.shares.len()} of {report.total}"
                                span { class: "section-rule" }
                            }
                            for s in report.shares.iter() {
                                {
                                    let share_id = s.share_id;
                                    let title = if s.name.is_empty() {
                                        format!("Share #{share_id}")
                                    } else {
                                        s.name.clone()
                                    };
                                    let status_cls = if s.active { "badge teal" } else { "badge" };
                                    let status_word = if s.active { "active" } else { "inactive" };
                                    let exp_word = if s.expired_days == 0 {
                                        "forever".to_string()
                                    } else if let Some(at) = s.expires_at {
                                        format!("expires {}", fmt::date(at))
                                    } else {
                                        format!("{}d", s.expired_days)
                                    };
                                    let pwd_badge = s.password.clone();
                                    let created_part = s
                                        .created_at
                                        .map(|t| format!(" · created {}", fmt::date(t)))
                                        .unwrap_or_default();
                                    let meta_line = format!(
                                        "{} · {} file(s) · {}{created_part} · #{share_id}",
                                        fmt::middle(&s.link, 48),
                                        s.file_count,
                                        fmt::bytes(s.size)
                                    );
                                    let copy_url = link_with_pwd(
                                        &s.link,
                                        s.password.as_deref().unwrap_or(""),
                                    );
                                    let open_url = s.link.clone();
                                    let open_pwd = s.password.clone().unwrap_or_default();
                                    let mut open_row = open.clone();
                                    let mut app_cancel = app.clone();
                                    let cancel_name = title.clone();
                                    let is_active = s.active;
                                    rsx! {
                                        div { class: "profile-row", key: "{share_id}",
                                            div { class: "ficon folder", Icon { name: "link", size: 16 } }
                                            div { class: "u-grow-min0",
                                                div { class: "profile-name",
                                                    span { class: "u-clip", "{title}" }
                                                    span { class: "{status_cls}", "{status_word}" }
                                                    if let Some(p) = pwd_badge {
                                                        span { class: "badge amber", "pwd: {p}" }
                                                    }
                                                    span { class: "badge", "{exp_word}" }
                                                }
                                                div { class: "profile-email u-clip",
                                                    "{meta_line}"
                                                }
                                            }
                                            div { class: "profile-actions",
                                                CopyBtn { text: copy_url, small: true }
                                                Btn {
                                                    small: true,
                                                    icon: Some("arrow-right"),
                                                    onclick: move |_| {
                                                        input.set(open_url.clone());
                                                        pwd.set(open_pwd.clone());
                                                        tab.set(ShareTab::Open);
                                                        open_row();
                                                    },
                                                    "Open"
                                                }
                                                if is_active {
                                                    Btn {
                                                        small: true,
                                                        kind: BtnKind::Danger,
                                                        icon: Some("x"),
                                                        onclick: move |_| {
                                                            app_cancel.modal.set(Modal::ShareCancel {
                                                                share_ids: vec![share_id],
                                                                names: vec![cancel_name.clone()],
                                                            });
                                                        },
                                                        "Cancel"
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        } else {
            match current {
                ShareLoad::Idle => {
                    let mut open2 = open.clone();
                    let mut open3 = open.clone();
                    let mut open4 = open.clone();
                    let pwd_status = pwd_state();
                    rsx! {
                        div { class: "view-body",
                            div { class: "share-hero",
                                div { class: "share-hero-icon", Icon { name: "link", size: 32 } }
                                div { class: "share-hero-title", "Open a share link" }
                                div { class: "share-hero-sub",
                                    "Paste a TeraBox share link to see what's inside — no sign-in needed to look. Any mirror domain, the ?surl= form, or the bare code all work."
                                }
                                div { class: "share-input-row",
                                    div { class: "u-flex-1",
                                        TextInput {
                                            value: input,
                                            big: true,
                                            mono: true,
                                            placeholder: "https://www.terabox.com/s/1AbcDeFg…",
                                            onenter: Callback::new(move |_| open2()),
                                        }
                                    }
                                    Btn {
                                        kind: BtnKind::Primary,
                                        icon: Some("arrow-right"),
                                        onclick: move |_| open3(),
                                        "Open"
                                    }
                                }
                                if pwd_status != 0 {
                                    div { class: "pwd-block",
                                        span { class: if pwd_status == 2 { "pwd-msg bad" } else { "pwd-msg" },
                                            if pwd_status == 2 {
                                                "Wrong password, try again"
                                            } else {
                                                "This link is protected"
                                            }
                                        }
                                        div { class: "pwd-row",
                                            span { class: "pwd-lock", Icon { name: "lock", size: 16 } }
                                            TextInput {
                                                value: pwd,
                                                password: true,
                                                mono: true,
                                                placeholder: "Password",
                                                onenter: Callback::new(move |_| open4()),
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                ShareLoad::Loading => rsx! {
                    div { class: "view-body",
                        div { class: "empty",
                            Spinner { size: 28 }
                            div { class: "empty-sub", "Reading the share…" }
                        }
                    }
                },
                ShareLoad::Error(msg, hint) => {
                    rsx! {
                        div { class: "view-body",
                            Empty {
                                icon: "alert",
                                title: "Couldn't read this link".to_string(),
                                sub: match hint { Some(h) => format!("{msg} — {h}"), None => msg },
                                Btn {
                                    icon: Some("chevron-left"),
                                    onclick: move |_| state.set(ShareLoad::Idle),
                                    "Try another link"
                                }
                            }
                        }
                    }
                }
                ShareLoad::Ready(info) => {
                    let title = share_title(&info);
                    let expires_soon = info
                        .expires_at
                        .map(|at| {
                            let now = std::time::SystemTime::now()
                                .duration_since(std::time::UNIX_EPOCH)
                                .map(|d| d.as_secs())
                                .unwrap_or(0);
                            at.saturating_sub(now) < 3 * 86_400
                        })
                        .unwrap_or(false);
                    let link = link_with_pwd(&input.peek(), &pwd.peek());
                    rsx! {
                        div { class: "view-body",
                            div { class: "share-card",
                                div { class: "ficon folder ficon-tile",
                                    Icon { name: "inbox", size: 22 }
                                }
                                div { class: "share-card-meta",
                                    div { class: "share-card-title", "{title}" }
                                    {
                                        let tally = full_tally().unwrap_or(ShareTally {
                                            files: info.files_seen,
                                            folders: info.folders_seen,
                                            total_bytes: info.total_bytes,
                                            complete: info.complete,
                                        });
                                        let plus = if tally.complete { "" } else { "+" };
                                        let link_count = link.clone();
                                        let app_count = app.clone();
                                        rsx! {
                                            div { class: "share-card-sub",
                                                span { "surl {info.code}" }
                                                span { "{fmt::bytes(tally.total_bytes)}{plus}" }
                                                span { "{tally.files}{plus} file(s)" }
                                                if tally.folders > 0 {
                                                    span { "{tally.folders}{plus} folder(s)" }
                                                }
                                                if let Some(at) = info.created_at {
                                                    span { "created {fmt::date(at)}" }
                                                }
                                                if !tally.complete {
                                                    Btn {
                                                        kind: BtnKind::Ghost,
                                                        small: true,
                                                        busy: counting(),
                                                        onclick: move |_| {
                                                            let Some(ops) = app_count.ops() else { return };
                                                            counting.set(true);
                                                            let req_link = link_count.clone();
                                                            let app = app_count.clone();
                                                            spawn(async move {
                                                                let res = ops.share_count_with_password(&req_link, None).await;
                                                                counting.set(false);
                                                                match res {
                                                                    Ok(t) => {
                                                                        if link_with_pwd(&input.peek(), &pwd.peek()) == req_link {
                                                                            full_tally.set(Some(t));
                                                                        }
                                                                    }
                                                                    Err(e) => app.fail(&e),
                                                                }
                                                            });
                                                        },
                                                        "Count full size"
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                                if let Some(at) = info.expires_at {
                                    span { class: "badge", class: if expires_soon { "coral" } else { "" },
                                        Icon { name: "clock", size: 11 }
                                        "expires {fmt::date(at)}"
                                    }
                                } else {
                                    span { class: "badge teal", "no expiry" }
                                }
                            }
                            div { class: "thead",
                                span { class: "u-col-22" }
                                span { class: "c-name", "Name" }
                                span { class: "c-size", "Size" }
                                span { class: "c-date", "Modified" }
                                span { class: "tree-acts" }
                            }
                            {tree(&app, &link, &info.entries, 0, expanded)}
                        }
                    }
                }
            }
        }
    }
}

fn collect_visible_thumbs(
    entries: &[ShareEntry],
    expanded: &HashSet<String>,
    thumbs: &HashMap<String, String>,
    inflight: &mut HashSet<String>,
    out: &mut Vec<String>,
) {
    for e in entries {
        if out.len() >= 120 {
            return;
        }
        if !e.is_dir {
            if let Some(url) = &e.thumb
                && !thumbs.contains_key(url)
                && inflight.insert(url.clone())
            {
                out.push(url.clone());
            }
        } else if expanded.contains(&e.path) {
            collect_visible_thumbs(&e.children, expanded, thumbs, inflight, out);
        }
    }
}

/// The share tree, indented by depth. Folders expand what the listing already carries;
/// a folder the request budget never reached says so instead of looking empty.
fn tree(
    app: &App,
    link: &str,
    entries: &[ShareEntry],
    depth: usize,
    mut expanded: Signal<HashSet<String>>,
) -> Element {
    rsx! {
        for e in entries.iter() {
            {
                let path = e.path.clone();
                let is_open = expanded.read().contains(&path);
                let has_children = !e.children.is_empty();
                let pad = 12 + depth * 22;
                let icon = if e.is_dir { "folder" } else { match fmt::file_kind(&e.name) { "media" => "film", "archive" => "archive", _ => "file" } };
                let thumb_uri = e
                    .thumb
                    .as_ref()
                    .and_then(|u| app.thumbs.read().get(u).filter(|s| !s.is_empty()).cloned());
                let preview_url = e.preview.clone().or_else(|| e.thumb.clone());
                let has_preview = !e.is_dir && preview_url.is_some();
                let dir_tally = if e.is_dir { Some(e.tally()) } else { None };
                let size = if let Some(dt) = dir_tally {
                    if dt.files > 0 {
                        let plus = if dt.complete { "" } else { "+" };
                        format!("{}{}", fmt::bytes(dt.total_bytes), plus)
                    } else {
                        "d".to_string()
                    }
                } else {
                    e.size.map(fmt::bytes).unwrap_or_else(|| "—".to_string())
                };
                let dir_note = dir_tally.and_then(|dt| {
                    if dt.files > 0 {
                        let plus = if dt.complete { "" } else { "+" };
                        Some(format!("{}{} file(s)", dt.files, plus))
                    } else {
                        None
                    }
                });
                let date = e.mtime.map(fmt::date).unwrap_or_else(|| "—".to_string());
                let path_toggle = path.clone();
                let path_toggle_dbl = path.clone();
                let is_dir = e.is_dir;
                let is_video = fmt::is_video(&e.name);
                let size_val = e.size.unwrap_or(0);
                let mtime_val = e.mtime;
                let mut app_dbl = app.clone();
                let name_dbl = e.name.clone();
                let path_preview_dbl = path.clone();
                let preview_dbl = preview_url.clone();
                let link_dbl = link.to_string();
                let mut app_eye = app.clone();
                let name_eye = e.name.clone();
                let path_eye = path.clone();
                let preview_eye = preview_url.unwrap_or_default();
                let link_eye = link.to_string();
                // Hoisted out of the rsx: an if-expression as a component prop inside a
                // keyed for-loop element miscompiles in this alpha (key/pool ordering).
                let caret = if is_open { "chevron-down" } else { "chevron-right" };
                let sibling_items: Vec<crate::state::PreviewItem> = entries
                    .iter()
                    .filter_map(|it| {
                        if it.is_dir {
                            return None;
                        }
                        let url = it.preview.clone().or_else(|| it.thumb.clone())?;
                        Some(crate::state::PreviewItem {
                            name: it.name.clone(),
                            path: it.path.clone(),
                            size: it.size.unwrap_or(0),
                            mtime: it.mtime,
                            preview_url: url,
                            is_video: fmt::is_video(&it.name),
                            share_link: Some(link.to_string()),
                        })
                    })
                    .collect();
                let sibling_items_dbl = sibling_items.clone();
                let sibling_items_eye = sibling_items;
                rsx! {
                    div {
                        class: "tree-row",
                        key: "{path}",
                        style: "padding-left: {pad}px",
                        ondoubleclick: move |_| {
                            if is_dir {
                                if has_children {
                                    let mut set = expanded.write();
                                    let p = path_toggle_dbl.clone();
                                    if !set.remove(&p) {
                                        set.insert(p);
                                    }
                                }
                            } else if let Some(url) = preview_dbl.as_ref() {
                                let p_key = path_preview_dbl.clone();
                                let modal = if let Some(pos) =
                                    sibling_items_dbl.iter().position(|it| it.path == p_key)
                                {
                                    Modal::Preview {
                                        items: sibling_items_dbl.clone(),
                                        index: pos,
                                    }
                                } else {
                                    Modal::Preview {
                                        items: vec![crate::state::PreviewItem {
                                            name: name_dbl.clone(),
                                            path: p_key,
                                            size: size_val,
                                            mtime: mtime_val,
                                            preview_url: url.clone(),
                                            is_video,
                                            share_link: Some(link_dbl.clone()),
                                        }],
                                        index: 0,
                                    }
                                };
                                app_dbl.modal.set(modal);
                            }
                        },
                        if e.is_dir {
                            button {
                                class: "tree-caret",
                                onclick: move |evt| {
                                    evt.stop_propagation();
                                    let mut set = expanded.write();
                                    // One use of the captured String: the alpha's rsx macro
                                    // miscompiles a capture used in both arms of an if.
                                    let p = path_toggle.clone();
                                    if !set.remove(&p) {
                                        set.insert(p);
                                    }
                                },
                                Icon { name: caret, size: 14 }
                            }
                        } else {
                            span { class: "u-col-22" }
                        }
                        span { class: "tree-name",
                            if let Some(uri) = thumb_uri {
                                img { class: "fthumb", src: "{uri}", alt: "" }
                            } else {
                                Icon { name: icon, size: 15 }
                            }
                            "{e.name}"
                            if let Some(note) = dir_note {
                                span { class: "tree-note", "{note}" }
                            }
                            if e.is_dir && e.unexpanded {
                                span { class: "tree-note", "not listed" }
                            }
                            if e.truncated {
                                span { class: "tree-note", "more inside" }
                            }
                        }
                        span { class: "c-size", "{size}" }
                        span { class: "c-date", "{date}" }
                        span { class: "tree-acts",
                            if has_preview {
                                IconBtn {
                                    icon: "eye",
                                    onclick: move |evt: MouseEvent| {
                                        evt.stop_propagation();
                                        let p_key = path_eye.clone();
                                        let modal = if let Some(pos) =
                                            sibling_items_eye.iter().position(|it| it.path == p_key)
                                        {
                                            Modal::Preview {
                                                items: sibling_items_eye.clone(),
                                                index: pos,
                                            }
                                        } else {
                                            Modal::Preview {
                                                items: vec![crate::state::PreviewItem {
                                                    name: name_eye.clone(),
                                                    path: p_key,
                                                    size: size_val,
                                                    mtime: mtime_val,
                                                    preview_url: preview_eye.clone(),
                                                    is_video,
                                                    share_link: Some(link_eye.clone()),
                                                }],
                                                index: 0,
                                            }
                                        };
                                        app_eye.modal.set(modal);
                                    },
                                }
                            }
                        }
                    }
                    if e.is_dir && is_open {
                        {tree(app, link, &e.children, depth + 1, expanded)}
                    }
                }
            }
        }
    }
}

/// The typed password rides the link as a `pwd` query param, so every downstream ops call —
/// this view's listing and the Download modal's pull — unlocks with it; core's `ShareRef` parses
/// it back out. An embedded `pwd` is replaced, not duplicated: the parser keeps the first
/// occurrence, so a stale one must not survive ahead of the fresh one. A blank field changes
/// nothing — "nothing typed" is not "erase the link's own password".
fn link_with_pwd(link: &str, pwd: &str) -> String {
    let link = link.trim();
    let pwd = pwd.trim();
    if pwd.is_empty() {
        return link.to_string();
    }
    let (base, query) = link.split_once('?').unwrap_or((link, ""));
    let mut out = String::from(base);
    out.push('?');
    for kv in query.split('&') {
        if !kv.is_empty() && !kv.starts_with("pwd=") {
            out.push_str(kv);
            out.push('&');
        }
    }
    out.push_str("pwd=");
    out.push_str(pwd);
    out
}

#[cfg(test)]
mod tests {
    use std::collections::{HashMap, HashSet};

    use terabox_core::share::ShareEntry;

    use super::{collect_visible_thumbs, link_with_pwd};

    #[test]
    fn collect_visible_thumbs_respects_expanded_cache_inflight_and_cap() {
        let root_file = ShareEntry {
            name: "a.jpg".into(),
            path: "/a.jpg".into(),
            thumb: Some("https://t/a".into()),
            ..Default::default()
        };
        let cached_file = ShareEntry {
            name: "cached.jpg".into(),
            path: "/cached.jpg".into(),
            thumb: Some("https://t/cached".into()),
            ..Default::default()
        };
        let inflight_file = ShareEntry {
            name: "busy.jpg".into(),
            path: "/busy.jpg".into(),
            thumb: Some("https://t/busy".into()),
            ..Default::default()
        };
        let child_open = ShareEntry {
            name: "c1.jpg".into(),
            path: "/open/c1.jpg".into(),
            thumb: Some("https://t/c1".into()),
            ..Default::default()
        };
        let child_closed = ShareEntry {
            name: "c2.jpg".into(),
            path: "/closed/c2.jpg".into(),
            thumb: Some("https://t/c2".into()),
            ..Default::default()
        };
        let open_dir = ShareEntry {
            name: "open".into(),
            path: "/open".into(),
            is_dir: true,
            children: vec![child_open],
            ..Default::default()
        };
        let closed_dir = ShareEntry {
            name: "closed".into(),
            path: "/closed".into(),
            is_dir: true,
            children: vec![child_closed],
            ..Default::default()
        };

        let mut expanded = HashSet::new();
        expanded.insert("/open".to_string());
        let mut thumbs = HashMap::new();
        thumbs.insert(
            "https://t/cached".to_string(),
            "data:image/png;base64,AA==".to_string(),
        );
        let mut inflight = HashSet::new();
        inflight.insert("https://t/busy".to_string());

        let mut out = Vec::new();
        collect_visible_thumbs(
            &[root_file, cached_file, inflight_file, open_dir, closed_dir],
            &expanded,
            &thumbs,
            &mut inflight,
            &mut out,
        );
        assert_eq!(
            out,
            vec!["https://t/a".to_string(), "https://t/c1".to_string()]
        );
        assert!(inflight.contains("https://t/a"));
        assert!(inflight.contains("https://t/c1"));
        assert!(!inflight.contains("https://t/c2"));
    }

    #[test]
    fn a_typed_password_rides_the_link() {
        assert_eq!(
            link_with_pwd("https://1024terabox.com/s/1AbCdEf", "ab12"),
            "https://1024terabox.com/s/1AbCdEf?pwd=ab12"
        );
        // The ?surl= form keeps its own param; the bare code grows a query.
        assert_eq!(
            link_with_pwd("https://terabox.com/sharing/link?surl=abc", "ab12"),
            "https://terabox.com/sharing/link?surl=abc&pwd=ab12"
        );
        assert_eq!(link_with_pwd("1AbCdEf", "ab12"), "1AbCdEf?pwd=ab12");
    }

    #[test]
    fn a_stale_embedded_password_is_replaced_not_duplicated() {
        assert_eq!(
            link_with_pwd("https://terabox.com/s/1AbCdEf?pwd=old1", "new2"),
            "https://terabox.com/s/1AbCdEf?pwd=new2"
        );
        assert_eq!(
            link_with_pwd("https://terabox.com/s/1x?pwd=old1&surl=y", "new2"),
            "https://terabox.com/s/1x?surl=y&pwd=new2"
        );
    }

    #[test]
    fn a_blank_field_leaves_the_link_alone() {
        assert_eq!(
            link_with_pwd(" https://terabox.com/s/1x?pwd=old1 ", "  "),
            "https://terabox.com/s/1x?pwd=old1"
        );
        assert_eq!(link_with_pwd("1x", ""), "1x");
    }
}
