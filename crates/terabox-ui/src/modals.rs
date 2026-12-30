//! Every parameterised or destructive action, behind one host. Modals own their draft state;
//! starting a transfer closes the modal and jumps to Transfers, where the run is live.

use std::collections::HashSet;
use std::path::PathBuf;
use std::time::Duration;

use dioxus_native::prelude::dioxus_vdom::spawn_forever;
use dioxus_native::prelude::*;
use terabox_core::ops::{DEFAULT_SAVE_TO, DupeGroup, Entry, Fetch, ShareCreate, find_dupes};

use crate::fmt;
use crate::opsx;
use crate::state::{App, Modal, RowStatus, View};
use crate::ui::{
    Btn, BtnKind, Check, CheckBox, CopyBtn, DrivePathInput, Icon, ModalShell, Spinner, TextInput,
};

#[component]
pub fn ModalHost() -> Element {
    let app = use_context::<App>();
    let modal = app.modal.read().clone();
    match modal {
        Modal::None => rsx! {},
        Modal::Download {
            title,
            source,
            is_dir,
            is_share,
        } => rsx! { DownloadModal { title, source, is_dir, is_share } },
        Modal::Upload { files, to } => rsx! { UploadModal { files, to } },
        Modal::ShareCreate { paths } => rsx! { ShareCreateModal { paths } },
        Modal::Delete { paths } => rsx! { DeleteModal { paths } },
        Modal::NewFolder { parent } => rsx! { NewFolderModal { parent } },
        Modal::Rename { path } => rsx! { RenameModal { path } },
        Modal::Move { paths } => rsx! { MoveModal { paths } },
        Modal::Copy { paths } => rsx! { CopyModal { paths } },
        Modal::Clean => rsx! { CleanModal {} },
        Modal::ShareResult {
            link,
            password,
            expires_at,
        } => rsx! { ShareResultModal { link, password, expires_at } },
        Modal::Logout { profile } => rsx! { LogoutModal { profile } },
        Modal::Preview { items, index } => rsx! { PreviewModal { items, index } },
        Modal::Dupes { dir, entries } => rsx! { DupesModal { dir, entries } },
        Modal::ShareSave { title, link } => rsx! { ShareSaveModal { title, link } },
        Modal::TrashDelete { fs_ids, names } => rsx! { TrashDeleteModal { fs_ids, names } },
        Modal::TrashClear => rsx! { TrashClearModal {} },
        Modal::ShareCancel { share_ids, names } => {
            rsx! { ShareCancelModal { share_ids, names } }
        }
    }
}

fn close(app: &App) -> Callback<()> {
    let mut app = app.clone();
    Callback::new(move |_| app.modal.set(Modal::None))
}

#[component]
fn DownloadModal(title: String, source: String, is_dir: bool, is_share: bool) -> Element {
    let mut app = use_context::<App>();
    let mut dest = use_signal(|| opsx::default_download_dir_for(&app).display().to_string());
    let force = use_signal(|| false);
    let root_ok = use_signal(|| false);
    let is_root = is_dir && source == "/";

    // Advanced knobs stay blank until typed: blank parses back to the core defaults, so anyone
    // who never opens the section sends exactly what the CLI sends.
    let mut advanced = use_signal(|| false);
    let concurrency = use_signal(String::new);
    let spans = use_signal(String::new);
    let keep_copy = use_signal(|| false);
    let save_to = use_signal(String::new);
    // Hoisted out of the rsx: an if-expression in a component prop miscompiles in this alpha.
    let advanced_chevron = if advanced() {
        "chevron-down"
    } else {
        "chevron-right"
    };

    let mut app_start = app.clone();
    let source_start = source.clone();
    let default_concurrency = app.default_concurrency();
    let default_spans = app.default_spans();
    let can_start = !dest.read().trim().is_empty() && (!is_root || root_ok());

    rsx! {
        ModalShell {
            title,
            onclose: close(&app),
            footer: rsx! {
                Btn { kind: BtnKind::Ghost, onclick: move |_| app.modal.set(Modal::None), "Cancel" }
                Btn {
                    kind: BtnKind::Primary,
                    icon: Some("download"),
                    disabled: !can_start,
                    onclick: move |_| {
                        let to = PathBuf::from(dest.peek().trim().to_string());
                        let staging = save_to.peek().trim().to_string();
                        let fetch = Fetch {
                            to: Some(to),
                            force: force(),
                            recursive: is_dir,
                            allow_root: is_root && root_ok(),
                            concurrency: knob(&concurrency.peek(), default_concurrency),
                            spans: knob(&spans.peek(), default_spans),
                            keep_copy: is_share && keep_copy(),
                            save_to: (is_share && !staging.is_empty()).then_some(staging),
                            ..Default::default()
                        };
                        opsx::download_fetch(
                            &app_start,
                            source_start.clone(),
                            is_share,
                            fetch,
                        );
                        app_start.modal.set(Modal::None);
                        app_start.view.set(View::Transfers);
                    },
                    "Download"
                }
            },
            div { class: "kv", b { "Source" } span { class: "mono", "{source}" } }
            if is_dir {
                div { class: "kv",
                    if is_share { "The whole share tree is fetched, folder structure included." }
                    else { "The folder tree is fetched, subfolders included." }
                }
            }
            div { class: "field",
                div { class: "field-label", "Download to" }
                div { class: "path-row",
                    TextInput { value: dest, mono: true, placeholder: "/home/you/Downloads" }
                    Btn {
                        icon: Some("open-folder"),
                        onclick: move |_| {
                            spawn(async move {
                                if let Some(p) = opsx::pick_folder().await {
                                    dest.set(p.display().to_string());
                                }
                            });
                        },
                        "Browse"
                    }
                }
            }
            Check { checked: force, label: "Re-download files that are already present locally".to_string() }
            if is_root {
                div { class: "u-spacer-12" }
                div { class: "warn-box",
                    Icon { name: "alert", size: 16 }
                    span { "This is the drive root — every file in the account will be pulled." }
                }
                Check { checked: root_ok, label: "I understand this downloads the entire drive".to_string() }
            }
            div { class: "u-spacer-12" }
            Btn {
                kind: BtnKind::Ghost,
                small: true,
                icon: Some(advanced_chevron),
                onclick: move |_| advanced.set(!advanced()),
                "Advanced"
            }
            if advanced() {
                div { class: "field",
                    div { class: "field-label", {format!("Files at once (default {default_concurrency})")} }
                    TextInput { value: concurrency, mono: true }
                }
                div { class: "field",
                    div { class: "field-label", {format!("Byte spans per large file (default {default_spans})")} }
                    TextInput { value: spans, mono: true }
                    div { class: "field-hint",
                        "Only raises throughput if the server's ceiling is per connection — the free tier's limit is measured per file."
                    }
                }
                if is_share {
                    Check { checked: keep_copy, label: "Keep the staged drive copy after downloading".to_string() }
                    div { class: "field",
                        div { class: "field-label", "Staging folder (empty = the profile's default)" }
                        // Staging only answers on core's fallback route; the direct share pull
                        // never touches the drive. The placeholder is the client's own default.
                        DrivePathInput { value: save_to, placeholder: DEFAULT_SAVE_TO }
                    }
                }
            }
        }
    }
}

/// Parse one advanced numeric knob. Blank or garbage keeps the core default — the fields start
/// empty, so an untouched Advanced section sends the CLI's defaults. Clamped to ≥1: a 0
/// concurrency would panic `buffer_unordered` downstream; core clamps too, but the face should
/// not send nonsense.
fn knob(text: &str, default: usize) -> usize {
    text.trim().parse::<usize>().unwrap_or(default).max(1)
}

#[component]
fn UploadModal(files: Vec<String>, to: String) -> Element {
    let mut app = use_context::<App>();
    let force = use_signal(|| false);
    let dest = use_signal(|| to.clone());
    let dest_now = {
        let s = dest.read().trim().to_string();
        if s.is_empty() { "/".to_string() } else { s }
    };
    let mut app_start = app.clone();
    let files_start = files.clone();
    let to_start = dest_now;

    rsx! {
        ModalShell {
            title: "Upload to drive".to_string(),
            onclose: close(&app),
            footer: rsx! {
                Btn { kind: BtnKind::Ghost, onclick: move |_| app.modal.set(Modal::None), "Cancel" }
                Btn {
                    kind: BtnKind::Primary,
                    icon: Some("upload"),
                    onclick: move |_| {
                        let sources: Vec<PathBuf> = files_start.iter().map(PathBuf::from).collect();
                        opsx::upload(&app_start, sources, to_start.clone(), force());
                        app_start.modal.set(Modal::None);
                        app_start.view.set(View::Transfers);
                    },
                    "Upload"
                }
            },
            div { class: "field",
                div { class: "field-label", "Destination folder in your Drive" }
                DrivePathInput { value: dest, placeholder: "/" }
            }
            div { class: "file-list",
                for f in files.iter() {
                    div { class: "file-item", key: "{f}",
                        Icon { name: "file", size: 14 }
                        span { class: "nm", "{fmt::middle(f, 60)}" }
                        span { class: "sz",
                            {
                                match std::fs::metadata(f) {
                                    Ok(m) => fmt::bytes(m.len()),
                                    Err(_) => "?".to_string(),
                                }
                            }
                        }
                    }
                }
            }
            Check { checked: force, label: "Name taken: keep both — the drive renames the arrival".to_string() }
        }
    }
}

#[component]
fn ShareCreateModal(paths: Vec<String>) -> Element {
    let mut app = use_context::<App>();
    let mut period = use_signal(|| 0u32);
    let code = use_signal(String::new);
    let mut busy = use_signal(|| false);
    let mut err = use_signal(|| None::<String>);

    let code_now = code.read().trim().to_string();
    let code_ok = code_now.is_empty()
        || (code_now.chars().count() == 4 && code_now.chars().all(|c| c.is_ascii_alphanumeric()));

    let app_create = app.clone();
    let paths_create = paths.clone();
    let n = paths.len();
    rsx! {
        ModalShell {
            title: "Create share link".to_string(),
            onclose: close(&app),
            footer: rsx! {
                Btn { kind: BtnKind::Ghost, onclick: move |_| app.modal.set(Modal::None), "Cancel" }
                Btn {
                    kind: BtnKind::Primary,
                    icon: Some("link"),
                    busy: busy(),
                    disabled: !code_ok,
                    onclick: move |_| {
                        let Some(ops) = app_create.ops() else { return };
                        busy.set(true);
                        err.set(None);
                        let mut app = app_create.clone();
                        let paths = paths_create.clone();
                        let create = ShareCreate {
                            period: period(),
                            password: (!code_now.is_empty()).then(|| code_now.clone()),
                        };
                        spawn_forever(async move {
                            match ops.share_create(None, &paths, &create).await {
                                Ok(created) => {
                                    app.bump_shares();
                                    app.modal.set(Modal::ShareResult {
                                        link: created.link,
                                        password: created.password,
                                        expires_at: created.expires_at,
                                    });
                                }
                                Err(e) => {
                                    if matches!(*app.modal.peek(), Modal::ShareCreate { .. }) {
                                        busy.set(false);
                                        err.set(Some(e.to_string()));
                                    } else {
                                        app.fail(&e);
                                    }
                                }
                            }
                        });
                    },
                    "Create link"
                }
            },
            div { class: "kv", b { "Sharing" } span { "{n} path(s)" } }
            div { class: "file-list",
                for p in paths.iter() {
                    div { class: "file-item", key: "{p}",
                        Icon { name: "link", size: 14 }
                        span { class: "nm mono", "{p}" }
                    }
                }
            }
            div { class: "field",
                div { class: "field-label", "Expires" }
                div { class: "segmented",
                    for (label, days) in [("Forever", 0u32), ("7 days", 7), ("30 days", 30)] {
                        button {
                            class: "seg",
                            class: if period() == days { "on" },
                            onclick: move |_| period.set(days),
                            "{label}"
                        }
                    }
                }
            }
            div { class: "field",
                div { class: "field-label", "Access code (optional)" }
                TextInput { value: code, mono: true, placeholder: "4 letters or digits — empty means public" }
                if !code_ok {
                    div { class: "field-hint u-coral", "The service accepts exactly 4 letters or digits." }
                }
            }
            if let Some(e) = err() {
                div { class: "form-error", Icon { name: "alert", size: 15 } span { "{e}" } }
            }
        }
    }
}

#[component]
fn DeleteModal(paths: Vec<String>) -> Element {
    let mut app = use_context::<App>();
    let mut busy = use_signal(|| false);
    let app_del = app.clone();
    let paths_del = paths.clone();
    let n = paths.len();

    rsx! {
        ModalShell {
            title: "Delete from drive".to_string(),
            onclose: close(&app),
            footer: rsx! {
                Btn { kind: BtnKind::Ghost, onclick: move |_| app.modal.set(Modal::None), "Cancel" }
                Btn {
                    kind: BtnKind::Danger,
                    icon: Some("trash"),
                    busy: busy(),
                    onclick: move |_| {
                        let Some(ops) = app_del.ops() else { return };
                        busy.set(true);
                        let mut app = app_del.clone();
                        let paths = paths_del.clone();
                        spawn_forever(async move {
                            let result = ops.delete(None, &paths).await;
                            app.modal.set(Modal::None);
                            let gone = match &result {
                                Ok(report) => report.deleted.clone(),
                                Err(_) => Vec::new(),
                            };
                            match result {
                                Ok(report) if report.complete() => {
                                    app.ok("Deleted", format!("{} path(s) removed", report.deleted.len()));
                                }
                                Ok(report) => {
                                    app.toast(
                                        crate::state::ToastKind::Error,
                                        "Some paths were not deleted",
                                        Some(
                                            report.failures.iter()
                                                .map(|f| format!("{}: {}", f.path, f.reason))
                                                .collect::<Vec<_>>()
                                                .join("; "),
                                        ),
                                    );
                                }
                                Err(e) => app.fail(&e),
                            }
                            app.bump_drive_until_gone(gone);
                            app.bump_trash();
                        });
                    },
                    "Delete"
                }
            },
            div { class: "kv", "This removes {n} path(s) from the drive. A folder takes everything beneath it." }
            div { class: "del-list",
                for p in paths.iter() {
                    div { class: "del-item", key: "{p}", "{p}" }
                }
            }
        }
    }
}

#[component]
fn ShareSaveModal(title: String, link: String) -> Element {
    let mut app = use_context::<App>();
    let dest = use_signal(|| app.drive_path.peek().clone());
    let dest_now = dest.read().trim().to_string();

    let app_save = app.clone();
    let link_save = link.clone();
    rsx! {
        ModalShell {
            title: "Save to Drive".to_string(),
            onclose: close(&app),
            footer: rsx! {
                Btn { kind: BtnKind::Ghost, onclick: move |_| app.modal.set(Modal::None), "Cancel" }
                Btn {
                    kind: BtnKind::Primary,
                    icon: Some("folder"),
                    onclick: move |_| {
                        let Some(ops) = app_save.ops() else { return };
                        let mut app = app_save.clone();
                        let link = link_save.clone();
                        let target = (!dest_now.is_empty()).then(|| dest_now.clone());
                        app.modal.set(Modal::None);
                        spawn_forever(async move {
                            let cancel = terabox_core::CancellationToken::new();
                            let reporter = terabox_core::progress::silent();
                            match ops
                                .share_save_to_drive(
                                    None,
                                    &link,
                                    None,
                                    target.as_deref(),
                                    true,
                                    &reporter,
                                    &cancel,
                                )
                                .await
                            {
                                Ok(report) => {
                                    app.ok(
                                        "Saved to Drive",
                                        format!(
                                            "{} saved, {} skipped → {}",
                                            report.saved, report.skipped, report.to
                                        ),
                                    );
                                    app.bump_drive_after_delete();
                                }
                                Err(e) => app.fail(&e),
                            }
                        });
                    },
                    "Save to Drive"
                }
            },
            div { class: "kv", b { "Share" } span { "{title}" } }
            div { class: "field",
                div { class: "field-label", "Destination folder in your Drive" }
                DrivePathInput { value: dest, placeholder: "/Media" }
                div { class: "field-hint", "Copies directly into your Drive on TeraBox's servers — nothing is downloaded locally. Leave blank to use the profile default. Press Tab or click to complete/drill down." }
            }
        }
    }
}

#[component]
fn NewFolderModal(parent: String) -> Element {
    let mut app = use_context::<App>();
    let name = use_signal(String::new);
    let mut busy = use_signal(|| false);
    let name_now = name.read().trim().to_string();
    let can_create = !name_now.is_empty();

    let app_create = app.clone();
    let parent_create = parent.clone();
    rsx! {
        ModalShell {
            title: "New folder".to_string(),
            onclose: close(&app),
            footer: rsx! {
                Btn { kind: BtnKind::Ghost, onclick: move |_| app.modal.set(Modal::None), "Cancel" }
                Btn {
                    kind: BtnKind::Primary,
                    icon: Some("folder"),
                    busy: busy(),
                    disabled: !can_create,
                    onclick: move |_| {
                        let Some(ops) = app_create.ops() else { return };
                        busy.set(true);
                        let mut app = app_create.clone();
                        let target = fmt::drive_join(&parent_create, &name_now);
                        spawn_forever(async move {
                            let result = ops.mkdir(None, &target).await;
                            app.modal.set(Modal::None);
                            match result {
                                Ok(report) => app.ok("Folder created", report.created),
                                Err(e) => app.fail(&e),
                            }
                            // mkdir settles asynchronously server-side, like delete.
                            app.bump_drive_after_delete();
                        });
                    },
                    "Create"
                }
            },
            div { class: "kv", b { "In" } span { class: "mono", "{parent}" } }
            div { class: "field",
                div { class: "field-label", "Folder name" }
                TextInput { value: name, placeholder: "A name the folder does not already hold" }
                div { class: "field-hint", "A name already taken here is refused — nothing is created twice." }
            }
        }
    }
}

#[component]
fn RenameModal(path: String) -> Element {
    let mut app = use_context::<App>();
    let basename = path.rsplit('/').next().unwrap_or_default().to_string();
    let name = use_signal(|| basename.clone());
    let mut busy = use_signal(|| false);
    let name_now = name.read().trim().to_string();
    let can_rename = !name_now.is_empty() && name_now != basename;

    let app_rename = app.clone();
    let path_rename = path.clone();
    rsx! {
        ModalShell {
            title: "Rename".to_string(),
            onclose: close(&app),
            footer: rsx! {
                Btn { kind: BtnKind::Ghost, onclick: move |_| app.modal.set(Modal::None), "Cancel" }
                Btn {
                    kind: BtnKind::Primary,
                    busy: busy(),
                    disabled: !can_rename,
                    onclick: move |_| {
                        let Some(ops) = app_rename.ops() else { return };
                        busy.set(true);
                        let mut app = app_rename.clone();
                        let src = path_rename.clone();
                        let newname = name_now.clone();
                        spawn_forever(async move {
                            let result = ops.rename(None, &src, &newname).await;
                            app.modal.set(Modal::None);
                            match result {
                                Ok(report) => {
                                    app.ok("Renamed", format!("{} → {}", report.from, report.to));
                                    app.bump_drive_until_renamed(report.from, report.to);
                                }
                                Err(e) => app.fail(&e),
                            }
                        });
                    },
                    "Rename"
                }
            },
            div { class: "kv", b { "Path" } span { class: "mono", "{path}" } }
            div { class: "field",
                div { class: "field-label", "New name" }
                TextInput { value: name, placeholder: "A bare name — no slashes" }
                div { class: "field-hint", "The entry stays in its folder; a name already taken there is refused." }
            }
        }
    }
}

#[component]
fn MoveModal(paths: Vec<String>) -> Element {
    let mut app = use_context::<App>();
    let dest = use_signal(|| "/".to_string());
    let dest_now = dest.read().trim().to_string();
    let can_move = !dest_now.is_empty();

    let app_move = app.clone();
    let paths_move = paths.clone();
    let n = paths.len();
    let field_label = if n == 1 {
        "Destination folder or new path"
    } else {
        "Destination folder"
    };
    let field_hint = if n == 1 {
        "Existing folder to move into, or a full new path under an existing parent. Collisions are refused."
    } else {
        "The destination folder must already exist; collisions are refused before anything moves."
    };
    rsx! {
        ModalShell {
            title: "Move in drive".to_string(),
            onclose: close(&app),
            footer: rsx! {
                Btn { kind: BtnKind::Ghost, onclick: move |_| app.modal.set(Modal::None), "Cancel" }
                Btn {
                    kind: BtnKind::Primary,
                    icon: Some("arrow-right"),
                    disabled: !can_move,
                    onclick: move |_| {
                        let Some(ops) = app_move.ops() else { return };
                        let mut app = app_move.clone();
                        let paths = paths_move.clone();
                        let dest = dest_now.clone();
                        // Close on start: the outcome arrives as a toast.
                        app.modal.set(Modal::None);
                        // Root scope: the modal is already closed, and its scope dies with this render.
                        spawn_forever(async move {
                            match ops.r#move(None, &paths, &dest).await {
                                Ok(report) => {
                                    let count = report.moved.len();
                                    app.ok("Moved", format!("{count} path(s) → {dest}"));
                                    // Moves settle asynchronously server-side, like delete.
                                    app.bump_drive_after_delete();
                                }
                                Err(e) => {
                                    app.toast(
                                        crate::state::ToastKind::Error,
                                        "Move failed",
                                        Some(e.to_string()),
                                    );
                                }
                            }
                        });
                    },
                    "Move"
                }
            },
            div { class: "kv", b { "Moving" } span { "{n} path(s)" } }
            div { class: "file-list",
                for p in paths.iter() {
                    div { class: "file-item", key: "{p}",
                        Icon { name: "arrow-right", size: 14 }
                        span { class: "nm mono", "{p}" }
                    }
                }
            }
            div { class: "field",
                div { class: "field-label", "{field_label}" }
                DrivePathInput { value: dest, placeholder: "/Documents" }
                div { class: "field-hint", "{field_hint}" }
            }
        }
    }
}

#[component]
fn CopyModal(paths: Vec<String>) -> Element {
    let mut app = use_context::<App>();
    let dest = use_signal(|| "/".to_string());
    let dest_now = dest.read().trim().to_string();
    let can_copy = !dest_now.is_empty();

    let app_copy = app.clone();
    let paths_copy = paths.clone();
    let n = paths.len();
    let field_label = if n == 1 {
        "Destination folder or new path"
    } else {
        "Destination folder"
    };
    let field_hint = if n == 1 {
        "Existing folder to copy into, or a full new path under an existing parent. Collisions are refused."
    } else {
        "The destination folder must already exist; collisions are refused before anything is copied."
    };
    rsx! {
        ModalShell {
            title: "Copy to drive".to_string(),
            onclose: close(&app),
            footer: rsx! {
                Btn { kind: BtnKind::Ghost, onclick: move |_| app.modal.set(Modal::None), "Cancel" }
                Btn {
                    kind: BtnKind::Primary,
                    icon: Some("copy"),
                    disabled: !can_copy,
                    onclick: move |_| {
                        let Some(ops) = app_copy.ops() else { return };
                        let mut app = app_copy.clone();
                        let paths = paths_copy.clone();
                        let dest = dest_now.clone();
                        // Close on start: the outcome arrives as a toast.
                        app.modal.set(Modal::None);
                        // Root scope: the modal is already closed, and its scope dies with this render.
                        spawn_forever(async move {
                            match ops.copy(None, &paths, &dest).await {
                                Ok(report) => {
                                    let count = report.copied.len();
                                    app.ok("Copied", format!("{count} path(s) → {dest}"));
                                    // Copies settle asynchronously server-side, like move/delete.
                                    app.bump_drive_after_delete();
                                }
                                Err(e) => {
                                    app.toast(
                                        crate::state::ToastKind::Error,
                                        "Copy failed",
                                        Some(e.to_string()),
                                    );
                                }
                            }
                        });
                    },
                    "Copy"
                }
            },
            div { class: "kv", b { "Copying" } span { "{n} path(s)" } }
            div { class: "file-list",
                for p in paths.iter() {
                    div { class: "file-item", key: "{p}",
                        Icon { name: "copy", size: 14 }
                        span { class: "nm mono", "{p}" }
                    }
                }
            }
            div { class: "field",
                div { class: "field-label", "{field_label}" }
                DrivePathInput { value: dest, placeholder: "/Documents" }
                div { class: "field-hint", "{field_hint}" }
            }
        }
    }
}

#[component]
fn CleanModal() -> Element {
    let mut app = use_context::<App>();
    let mut app_clean = app.clone();
    let mut older_days = use_signal(|| 0u64);
    let force = use_signal(|| false);

    let active_targets: HashSet<String> = app
        .transfers
        .read()
        .ops
        .iter()
        .flat_map(|op| op.rows.iter())
        .filter(|r| matches!(r.status, RowStatus::Active))
        .map(|r| r.path.clone())
        .collect();

    let mut removed: Vec<(String, String, u64)> = Vec::new();
    let mut refused: Vec<(String, String)> = Vec::new();
    if let Some(ops) = app.ops() {
        let plan = ops.transfers_prune_plan(Duration::from_secs(older_days() * 86_400), force());
        for job in plan.removed {
            let label = if job.direction == terabox_core::transfer::Direction::Upload {
                match (&job.local, &job.target) {
                    (Some(local), Some(target)) => {
                        format!("upload {} → {}", local.display(), target.display())
                    }
                    (None, Some(target)) => format!("upload {}", target.display()),
                    _ => job.key.clone(),
                }
            } else {
                job.target
                    .as_ref()
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|| job.key.clone())
            };
            let active_hit = job
                .target
                .as_ref()
                .is_some_and(|p| active_targets.contains(&p.display().to_string()))
                || job
                    .local
                    .as_ref()
                    .is_some_and(|p| active_targets.contains(&p.display().to_string()));
            if active_hit {
                refused.push((label, "currently transferring".to_string()));
            } else {
                removed.push((job.key, label, job.bytes_present));
            }
        }
        for r in plan.refused {
            let label = r
                .target
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or(r.key);
            refused.push((label, r.reason.to_string()));
        }
    }

    let keys: Vec<String> = removed.iter().map(|(k, _, _)| k.clone()).collect();
    let n = removed.len();
    let total_bytes: u64 = removed.iter().map(|(_, _, b)| *b).sum();

    rsx! {
        ModalShell {
            title: "Clean up unfinished transfers".to_string(),
            wide: true,
            onclose: close(&app),
            footer: rsx! {
                Btn { kind: BtnKind::Ghost, onclick: move |_| app.modal.set(Modal::None), "Cancel" }
                Btn {
                    kind: BtnKind::Danger,
                    icon: Some("trash"),
                    disabled: n == 0,
                    onclick: move |_| {
                        opsx::prune(&app_clean, keys.clone());
                        app_clean.modal.set(Modal::None);
                    },
                    "Remove {n} partial(s)"
                }
            },
            div { class: "kv", "Nothing is removed that is not named here first. Active downloads are skipped." }
            div { class: "field",
                div { class: "field-label", "Age cutoff" }
                div { class: "segmented",
                    for (label, days) in [("All", 0u64), ("1 day", 1), ("7 days", 7), ("30 days", 30)] {
                        button {
                            class: "seg",
                            class: if older_days() == days { "on" },
                            onclick: move |_| older_days.set(days),
                            "{label}"
                        }
                    }
                }
            }
            Check { checked: force, label: "Include complete partials (ready to finish)".to_string() }
            if removed.is_empty() && refused.is_empty() {
                div { class: "kv u-mt-10", "No partials match this filter." }
            }
            if !removed.is_empty() {
                div { class: "section-title", "Will remove · {n} ({fmt::bytes(total_bytes)})" }
                div { class: "del-list",
                    for (key, target, bytes) in removed.iter() {
                        div { class: "del-item", key: "{key}",
                            "{fmt::middle(target, 70)} · {fmt::bytes(*bytes)}"
                        }
                    }
                }
            }
            if !refused.is_empty() {
                div { class: "section-title", "Kept" }
                for (label, reason) in refused.iter() {
                    div { class: "kv", key: "{label}",
                        b { "{fmt::middle(label, 36)}" } span { "{reason}" }
                    }
                }
            }
        }
    }
}

#[component]
fn ShareResultModal(link: String, password: Option<String>, expires_at: Option<u64>) -> Element {
    let mut app = use_context::<App>();
    rsx! {
        ModalShell {
            title: "Share link created".to_string(),
            onclose: close(&app),
            footer: rsx! {
                Btn { kind: BtnKind::Primary, onclick: move |_| app.modal.set(Modal::None), "Done" }
            },
            div { class: "link-box",
                span { class: "link-text", "{link}" }
                CopyBtn { text: link.clone(), small: true }
            }
            if let Some(pwd) = &password {
                div { class: "kv", b { "Access code" } span { class: "mono", "{pwd}" } }
            }
            div { class: "kv", b { "Expires" }
                span {
                    match expires_at {
                        Some(at) => fmt::date(at),
                        None => "never".to_string(),
                    }
                }
            }
        }
    }
}

#[component]
fn LogoutModal(profile: String) -> Element {
    let mut app = use_context::<App>();
    let mut busy = use_signal(|| false);
    let app_out = app.clone();
    let profile_out = profile.clone();

    rsx! {
        ModalShell {
            title: "Log out {profile}".to_string(),
            onclose: close(&app),
            footer: rsx! {
                Btn { kind: BtnKind::Ghost, onclick: move |_| app.modal.set(Modal::None), "Cancel" }
                Btn {
                    kind: BtnKind::Danger,
                    icon: Some("logout"),
                    busy: busy(),
                    onclick: move |_| {
                        let Some(ops) = app_out.ops() else { return };
                        busy.set(true);
                        let mut app = app_out.clone();
                        let profile = profile_out.clone();
                        spawn_forever(async move {
                            let result = ops.auth_logout(Some(&profile), false);
                            app.modal.set(Modal::None);
                            match result {
                                Ok(_) => {
                                    app.clear_thumb_caches();
                                    app.ok("Logged out", format!("profile {profile} removed"));
                                    app.refresh_account();
                                    app.bump_drive();
                                    app.bump_trash();
                                    app.bump_shares();
                                }
                                Err(e) => app.fail(&e),
                            }
                        });
                    },
                    "Log out"
                }
            },
            div { class: "kv",
                "The profile's session and any stored password are deleted. Files already in the drive are untouched."
            }
        }
    }
}

const ZOOM_STOPS: &[u32] = &[25, 50, 75, 100, 150, 200, 300, 400];

/// Snap `current_pct` to the next higher (`dir > 0`) or lower (`dir < 0`) breakpoint.
fn snap_zoom_step(current_pct: f64, dir: isize) -> u32 {
    if dir > 0 {
        for &stop in ZOOM_STOPS {
            if (stop as f64) > current_pct + 0.5 {
                return stop;
            }
        }
        *ZOOM_STOPS.last().unwrap_or(&400)
    } else if dir < 0 {
        for &stop in ZOOM_STOPS.iter().rev() {
            if (stop as f64) < current_pct - 0.5 {
                return stop;
            }
        }
        *ZOOM_STOPS.first().unwrap_or(&25)
    } else {
        current_pct.round().clamp(25.0, 400.0) as u32
    }
}

/// Actual-pixel zoom percentage when fitting `(nat_w, nat_h)` inside `(stage_w, stage_h)`.
/// Never upscales past 100% in Fit mode.
fn effective_fit_pct(nat_w: u32, nat_h: u32, stage_w: f64, stage_h: f64) -> f64 {
    if nat_w == 0 || nat_h == 0 || stage_w <= 0.0 || stage_h <= 0.0 {
        return 100.0;
    }
    let sx = stage_w / nat_w as f64;
    let sy = stage_h / nat_h as f64;
    (sx.min(sy).min(1.0) * 100.0).max(1.0)
}

/// Read `(width, height)` from a `data:image/...;base64,...` URI without decoding all pixels.
fn image_dims_from_data_uri(uri: &str) -> Option<(u32, u32)> {
    use base64::Engine;
    let (_, b64) = uri.split_once(";base64,")?;
    let bytes = base64::engine::general_purpose::STANDARD.decode(b64).ok()?;
    let reader = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .ok()?;
    reader.into_dimensions().ok()
}

/// Cap pan offset so the image's edge never moves past the stage center (50% over-pan).
fn clamp_pan(pan_x: f64, pan_y: f64, disp_w: f64, disp_h: f64) -> (f64, f64) {
    let max_x = (disp_w * 0.5).max(0.0);
    let max_y = (disp_h * 0.5).max(0.0);
    (pan_x.clamp(-max_x, max_x), pan_y.clamp(-max_y, max_y))
}

const MAX_FULL_PREVIEW_BYTES: u64 = 120 * 1024 * 1024;
/// 5 GiB LRU cap for temporary full-resolution preview downloads.
pub const PREVIEW_CACHE_MAX_BYTES: u64 = 5 * 1024 * 1024 * 1024;
/// `vello_gpu` panics if a single uploaded image texture exceeds 4096×4096.
/// Splitting larger full-res images into `2048×2048` tiles lets us render 24MP/45MP+ images
/// at genuine 1:1 pixel resolution with smooth GPU pan & zoom.
const MAX_GPU_IMAGE_DIM: u32 = 4096;
const PREVIEW_TILE_SIZE: u32 = 2048;

pub fn preview_cache_dir() -> PathBuf {
    std::env::temp_dir().join("terabox-preview")
}

fn collect_cache_files(dir: &std::path::Path) -> Vec<(PathBuf, u64, std::time::SystemTime)> {
    let mut files = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return files;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            files.extend(collect_cache_files(&path));
        } else if let Ok(meta) = entry.metadata()
            && meta.is_file()
        {
            let mtime = meta.modified().unwrap_or(std::time::UNIX_EPOCH);
            files.push((path, meta.len(), mtime));
        }
    }
    files
}

pub fn preview_cache_usage() -> u64 {
    collect_cache_files(&preview_cache_dir())
        .into_iter()
        .map(|(_, len, _)| len)
        .sum()
}

pub fn clear_preview_cache() {
    let _ = std::fs::remove_dir_all(preview_cache_dir());
}

fn prune_preview_cache_in(dir: &std::path::Path, max_bytes: u64) {
    let mut files = collect_cache_files(dir);
    let mut total: u64 = files.iter().map(|(_, len, _)| *len).sum();
    if total <= max_bytes {
        return;
    }
    // Evict oldest-modified entries first.
    files.sort_by_key(|(_, _, mtime)| *mtime);
    for (path, len, _) in files {
        if total <= max_bytes {
            break;
        }
        if std::fs::remove_file(&path).is_ok() {
            total = total.saturating_sub(len);
            if let Some(parent) = path.parent()
                && parent != dir
            {
                let _ = std::fs::remove_dir(parent);
            }
        }
    }
}

/// Adjust pan offset when zooming from `old_pct` to `new_pct` so the point at
/// `cursor_from_center` stays visually anchored.
fn zoom_pan_to_cursor(
    pan: (f64, f64),
    cursor_from_center: (f64, f64),
    old_pct: f64,
    new_pct: f64,
) -> (f64, f64) {
    if old_pct <= 0.0 || new_pct <= 0.0 {
        return pan;
    }
    let ratio = new_pct / old_pct;
    (
        cursor_from_center.0 - (cursor_from_center.0 - pan.0) * ratio,
        cursor_from_center.1 - (cursor_from_center.1 - pan.1) * ratio,
    )
}

#[derive(Clone, PartialEq)]
struct PreviewTile {
    uri: String,
    x: u32,
    y: u32,
    w: u32,
    h: u32,
}

#[derive(Clone, PartialEq)]
struct PreviewPayload {
    natural_dims: Option<(u32, u32)>,
    tiles: Vec<PreviewTile>,
    exif: Option<crate::exif::ExifInfo>,
}

/// Partition `(w, h)` into non-overlapping tiles of at most `tile_max × tile_max`.
fn compute_tile_rects(w: u32, h: u32, tile_max: u32) -> Vec<(u32, u32, u32, u32)> {
    if w == 0 || h == 0 || tile_max == 0 {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut y = 0;
    while y < h {
        let th = (h - y).min(tile_max);
        let mut x = 0;
        while x < w {
            let tw = (w - x).min(tile_max);
            out.push((x, y, tw, th));
            x += tw;
        }
        y += th;
    }
    out
}

fn encode_tile_uri(img: &image::DynamicImage) -> Result<String, String> {
    use base64::Engine;
    let mut buf = Vec::new();
    if img.color().has_alpha() {
        img.write_to(&mut std::io::Cursor::new(&mut buf), image::ImageFormat::Png)
            .map_err(|e| e.to_string())?;
        Ok(format!(
            "data:image/png;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(&buf)
        ))
    } else {
        let rgb = img.to_rgb8();
        let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut buf, 95);
        enc.encode_image(&rgb).map_err(|e| e.to_string())?;
        Ok(format!(
            "data:image/jpeg;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(&buf)
        ))
    }
}

/// Load a full-resolution Drive image preview via a temp download, honoring EXIF orientation.
/// Images larger than `4096×4096` are split into `2048×2048` tiles so the full 24MP/45MP+ image
/// renders at true 1:1 pixels without hitting `vello_gpu`'s texture limit.
async fn load_full_res_preview(
    ops: &terabox_core::ops::Ops,
    remote_path: &str,
    file_name: &str,
    size: u64,
    progress_tx: Option<tokio::sync::mpsc::UnboundedSender<(u64, u64)>>,
) -> Result<PreviewPayload, String> {
    use base64::Engine;
    use image::ImageDecoder;
    use std::hash::{Hash, Hasher};

    if size > MAX_FULL_PREVIEW_BYTES {
        return Err(format!(
            "File too large for in-app preview ({})",
            fmt::bytes(size)
        ));
    }

    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    remote_path.hash(&mut hasher);
    size.hash(&mut hasher);
    let bucket = format!("{:016x}", hasher.finish());
    let cache_root = preview_cache_dir();
    let dir = cache_root.join(bucket);
    let local = dir.join(file_name);

    let cached_ok = std::fs::metadata(&local)
        .map(|m| m.is_file() && m.len() > 0 && (size == 0 || m.len() == size))
        .unwrap_or(false);
    if !cached_ok {
        let _ = std::fs::create_dir_all(&dir);
        let fetch = Fetch {
            to: Some(dir.clone()),
            force: true,
            ..Default::default()
        };
        if let Some(tx) = progress_tx {
            let received = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
            let total = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(size));
            let _ = tx.send((0, size));
            let report: terabox_core::progress::Reporter = std::sync::Arc::new(move |ev| {
                use std::sync::atomic::Ordering::Relaxed;
                use terabox_core::progress::Event;
                match ev {
                    Event::Planned { bytes, .. } => {
                        total.store(bytes, Relaxed);
                        let _ = tx.send((received.load(Relaxed), bytes));
                    }
                    Event::Chunk { bytes, .. } => {
                        let got = received.fetch_add(bytes, Relaxed) + bytes;
                        let _ = tx.send((got, total.load(Relaxed)));
                    }
                    _ => {}
                }
            });
            let cancel = terabox_core::CancellationToken::new();
            ops.get_with_progress(None, remote_path, &fetch, &report, &cancel)
                .await
                .map_err(|e| e.to_string())?;
        } else {
            ops.get(None, remote_path, &fetch)
                .await
                .map_err(|e| e.to_string())?;
        }
        prune_preview_cache_in(&cache_root, PREVIEW_CACHE_MAX_BYTES);
    }

    let local_for_decode = local.clone();
    tokio::task::spawn_blocking(move || {
        let raw = std::fs::read(&local_for_decode).map_err(|e| e.to_string())?;
        let reader = image::ImageReader::new(std::io::Cursor::new(&raw))
            .with_guessed_format()
            .map_err(|e| e.to_string())?;
        let format = reader.format();
        let mut decoder = reader.into_decoder().map_err(|e| e.to_string())?;
        let orientation = decoder
            .orientation()
            .unwrap_or(image::metadata::Orientation::NoTransforms);
        let exif = decoder
            .exif_metadata()
            .ok()
            .flatten()
            .and_then(|bytes| crate::exif::parse_exif(&bytes));
        let (w, h) = decoder.dimensions();

        if orientation == image::metadata::Orientation::NoTransforms
            && w <= MAX_GPU_IMAGE_DIM
            && h <= MAX_GPU_IMAGE_DIM
            && let Some(mime) = format.map(|f| f.to_mime_type())
        {
            let uri = format!(
                "data:{mime};base64,{}",
                base64::engine::general_purpose::STANDARD.encode(&raw)
            );
            return Ok(PreviewPayload {
                natural_dims: Some((w, h)),
                tiles: vec![PreviewTile {
                    uri,
                    x: 0,
                    y: 0,
                    w,
                    h,
                }],
                exif,
            });
        }

        let mut img = image::DynamicImage::from_decoder(decoder).map_err(|e| e.to_string())?;
        img.apply_orientation(orientation);
        let (nw, nh) = (img.width(), img.height());

        if nw <= MAX_GPU_IMAGE_DIM && nh <= MAX_GPU_IMAGE_DIM {
            let uri = encode_tile_uri(&img)?;
            return Ok(PreviewPayload {
                natural_dims: Some((nw, nh)),
                tiles: vec![PreviewTile {
                    uri,
                    x: 0,
                    y: 0,
                    w: nw,
                    h: nh,
                }],
                exif,
            });
        }

        let rects = compute_tile_rects(nw, nh, PREVIEW_TILE_SIZE);
        let mut tiles = Vec::with_capacity(rects.len());
        for (x, y, tw, th) in rects {
            let tile_img = img.crop_imm(x, y, tw, th);
            let uri = encode_tile_uri(&tile_img)?;
            tiles.push(PreviewTile {
                uri,
                x,
                y,
                w: tw,
                h: th,
            });
        }
        Ok(PreviewPayload {
            natural_dims: Some((nw, nh)),
            tiles,
            exif,
        })
    })
    .await
    .map_err(|e| e.to_string())?
}

fn format_zoom_label(pct: f64) -> String {
    let ratio = pct / 100.0;
    if (ratio - ratio.round()).abs() < 0.005 {
        format!("{pct:.0}% ({ratio:.1}x)")
    } else {
        format!("{pct:.0}% ({ratio:.2}x)")
    }
}

#[component]
fn PreviewModal(items: Vec<crate::state::PreviewItem>, index: usize) -> Element {
    let mut app = use_context::<App>();
    let mut zoom_pct = use_signal(|| None::<u32>);
    let mut pan = use_signal(|| (0.0f64, 0.0f64));
    let mut drag = use_signal(|| None::<(f64, f64, f64, f64)>);
    let mut last_idx = use_signal(|| index);
    let mut last_wheel = use_signal(|| None::<std::time::Instant>);
    let mut full_cache = use_signal(std::collections::HashMap::<String, PreviewPayload>::new);
    let mut dl_progress = use_signal(|| None::<(u64, u64)>);

    let total = items.len();
    let safe_idx = if total == 0 { 0 } else { index.min(total - 1) };
    if *last_idx.peek() != safe_idx {
        last_idx.set(safe_idx);
        if !app.prefs.peek().preview_retain_view {
            zoom_pct.set(None);
            pan.set((0.0, 0.0));
        }
        drag.set(None);
    }

    let Some(item) = items.get(safe_idx).cloned() else {
        return rsx! {
            ModalShell {
                title: "Preview".to_string(),
                wide: true,
                onclose: close(&app),
                footer: rsx! {
                    Btn { kind: BtnKind::Ghost, onclick: move |_| app.modal.set(Modal::None), "Close" }
                },
                div { class: "preview-stage",
                    span { class: "muted", "No preview available." }
                }
            }
        };
    };

    let name = item.name;
    let path = item.path;
    let size = item.size;
    let mtime = item.mtime;
    let preview_url = item.preview_url;
    let is_video = item.is_video;
    let share_link = item.share_link;

    let mut app_dl = app.clone();
    let mut app_save = app.clone();
    let mut app_share_dl = app.clone();
    let app_prev = app.clone();
    let app_next = app.clone();
    let app_keep = app.clone();
    let app_expand = app.clone();
    let app_full = app.clone();
    let app_exif = app.clone();
    let app_film = app.clone();
    let path_dl = path.clone();
    let has_share = share_link.is_some();
    let can_full_res = !is_video && !has_share;
    let full_res_pref = app.prefs.read().preview_full_res;
    let exif_detailed = app.prefs.read().preview_exif_detailed;
    let show_filmstrip = app.prefs.read().preview_filmstrip;
    let use_full_res = can_full_res && full_res_pref;
    let slink_save = share_link.clone().unwrap_or_default();
    let slink_dl = share_link.unwrap_or_default();
    let name_save = name.clone();

    let desired_key = (
        preview_url.clone(),
        path.clone(),
        name.clone(),
        size,
        use_full_res,
    );
    let mut key_sig = use_signal(|| desired_key.clone());
    if *key_sig.peek() != desired_key {
        key_sig.set(desired_key);
    }
    let app_fetch = app.clone();
    let loaded = use_resource(move || {
        let (url, rpath, fname, fsize, full_mode) = key_sig();
        let app = app_fetch.clone();
        async move {
            if full_mode {
                let cache_key = format!("full:{rpath}:{fsize}");
                if let Some(hit) = full_cache.peek().get(&cache_key).cloned() {
                    dl_progress.set(None);
                    return Ok(hit);
                }
                let Some(ops) = app.ops() else {
                    return Err("Client not ready".to_string());
                };
                let (ptx, mut prx) = tokio::sync::mpsc::unbounded_channel::<(u64, u64)>();
                dl_progress.set(Some((0, fsize)));
                let mut dl_prog_drain = dl_progress;
                spawn(async move {
                    while let Some(pair) = prx.recv().await {
                        dl_prog_drain.set(Some(pair));
                    }
                });
                let res = load_full_res_preview(&ops, &rpath, &fname, fsize, Some(ptx)).await;
                dl_progress.set(None);
                let payload = res?;
                full_cache.write().insert(cache_key, payload.clone());
                return Ok(payload);
            }
            dl_progress.set(None);
            if let Some(hit) = app.thumbs.peek().get(&url).cloned() {
                let dims = image_dims_from_data_uri(&hit);
                let (w, h) = dims.unwrap_or((0, 0));
                return Ok(PreviewPayload {
                    natural_dims: dims,
                    tiles: vec![PreviewTile {
                        uri: hit,
                        x: 0,
                        y: 0,
                        w,
                        h,
                    }],
                    exif: None,
                });
            }
            let Some(ops) = app.ops() else {
                return Err("Client not ready".to_string());
            };
            match ops.fetch_thumbnail(&url).await {
                Ok(uri) => {
                    let dims = image_dims_from_data_uri(&uri);
                    let (w, h) = dims.unwrap_or((0, 0));
                    app.insert_thumb(url, uri.clone());
                    Ok(PreviewPayload {
                        natural_dims: dims,
                        tiles: vec![PreviewTile {
                            uri,
                            x: 0,
                            y: 0,
                            w,
                            h,
                        }],
                        exif: None,
                    })
                }
                Err(e) => Err(e.to_string()),
            }
        }
    });

    // Prefetch immediate adjacent previews into `app.thumbs` so stepping feels instant.
    let adj_urls: Vec<String> = [
        safe_idx.checked_sub(1),
        (safe_idx + 1 < total).then_some(safe_idx + 1),
    ]
    .into_iter()
    .flatten()
    .filter_map(|i| items.get(i).map(|it| it.preview_url.clone()))
    .collect();
    let app_pf = app.clone();
    use_effect(use_reactive!(|adj_urls| {
        let Some(ops) = app_pf.ops() else { return };
        for u in adj_urls.iter().cloned() {
            if app_pf.thumbs.peek().contains_key(&u) {
                continue;
            }
            let ops = ops.clone();
            let app_ins = app_pf.clone();
            dioxus_native::prelude::dioxus_vdom::spawn_forever(async move {
                if let Ok(uri) = ops.fetch_thumbnail(&u).await {
                    app_ins.insert_thumb(u, uri);
                }
            });
        }
    }));

    let date_str = mtime.map(fmt::date).unwrap_or_else(|| "—".to_string());
    let can_prev = safe_idx > 0;
    let can_next = safe_idx + 1 < total;
    let retain_view = app.prefs.read().preview_retain_view;
    let expanded = app.prefs.read().preview_expanded;
    let win = use_hook(crate::current_window);
    let win_drop = win.clone();
    let win_btn = win.clone();
    let mut os_fullscreen = app.os_fullscreen;
    let mut entered_os_fs = use_signal(|| false);
    use_drop(move || {
        if *entered_os_fs.peek() {
            crate::set_window_fullscreen(win_drop.as_ref(), false);
            os_fullscreen.set(false);
        }
    });

    let (loaded_dims, loaded_exif): (Option<(u32, u32)>, Option<crate::exif::ExifInfo>) =
        match &*loaded.read() {
            Some(Ok(p)) => (p.natural_dims, p.exif.clone()),
            _ => (None, None),
        };
    let (stage_w, stage_h) = if expanded {
        (1280.0f64, 760.0f64)
    } else {
        (560.0f64, 420.0f64)
    };
    let fit_pct = loaded_dims
        .map(|(w, h)| effective_fit_pct(w, h, stage_w, stage_h))
        .unwrap_or(100.0);
    let current_zoom = zoom_pct();
    let display_pct = current_zoom.map(|z| z as f64).unwrap_or(fit_pct);
    let zoom_label = if current_zoom.is_none() {
        format!("Fit · {}", format_zoom_label(display_pct))
    } else {
        format_zoom_label(display_pct)
    };
    let dims_label = loaded_dims.map(|(w, h)| format!("{w} × {h} px"));
    let (disp_w, disp_h) = match (current_zoom, loaded_dims) {
        (Some(z), Some((nw, nh))) => (
            nw as f64 * (z as f64 / 100.0),
            nh as f64 * (z as f64 / 100.0),
        ),
        (Some(z), None) => {
            let s = z as f64 / 100.0;
            (stage_w * s, stage_h * s)
        }
        (None, Some((nw, nh))) => {
            let s = fit_pct / 100.0;
            (nw as f64 * s, nh as f64 * s)
        }
        (None, None) => (stage_w, stage_h),
    };
    let (raw_pan_x, raw_pan_y) = pan();
    let (pan_x, pan_y) = clamp_pan(raw_pan_x, raw_pan_y, disp_w, disp_h);
    let is_panning = drag.read().is_some();
    let stage_class = match (is_panning, expanded) {
        (true, true) => "preview-stage panning expanded",
        (true, false) => "preview-stage panning",
        (false, true) => "preview-stage expanded",
        (false, false) => "preview-stage",
    };
    let img_style = match (current_zoom, loaded_dims) {
        (Some(_), Some(_)) => {
            format!(
                "width: {disp_w:.1}px; height: {disp_h:.1}px; max-width: none; max-height: none; transform: translate({pan_x:.1}px, {pan_y:.1}px);"
            )
        }
        (Some(z), None) => {
            let s = z as f64 / 100.0;
            format!("transform: translate({pan_x:.1}px, {pan_y:.1}px) scale({s:.3});")
        }
        (None, _) => format!("transform: translate({pan_x:.1}px, {pan_y:.1}px);"),
    };

    let counter_label = format!("{} / {total}", safe_idx + 1);
    let keep_class = if retain_view { "seg on" } else { "seg" };
    let expand_class = if expanded { "seg on" } else { "seg" };
    let expand_label = if expanded {
        "Exit fullscreen"
    } else {
        "Fullscreen"
    };
    let os_fs_active = os_fullscreen();
    let os_fs_class = if os_fs_active { "seg on" } else { "seg" };
    let os_fs_label = if os_fs_active { "Exit F11" } else { "F11" };
    let app_os_fs = app.clone();
    let full_class = if full_res_pref { "seg on" } else { "seg" };
    let film_class = if show_filmstrip { "seg on" } else { "seg" };

    rsx! {
        ModalShell {
            title: fmt::middle(&name, 56),
            wide: true,
            expanded: expanded || os_fs_active,
            chromeless: os_fs_active,
            onclose: close(&app),
            footer: rsx! {
                if total > 1 {
                    div { class: "preview-nav",
                        Btn {
                            kind: BtnKind::Ghost,
                            small: true,
                            icon: Some("chevron-left"),
                            disabled: !can_prev,
                            onclick: move |_| app_prev.preview_step(-1),
                            "Prev"
                        }
                        span { class: "preview-counter mono", "{counter_label}" }
                        Btn {
                            kind: BtnKind::Ghost,
                            small: true,
                            disabled: !can_next,
                            onclick: move |_| app_next.preview_step(1),
                            "Next"
                        }
                    }
                }
                Btn { kind: BtnKind::Ghost, onclick: move |_| app.modal.set(Modal::None), "Close" }
                if has_share {
                    Btn {
                        icon: Some("folder"),
                        onclick: move |_| {
                            app_save.modal.set(Modal::ShareSave {
                                title: name_save.clone(),
                                link: slink_save.clone(),
                            });
                        },
                        "Save to Drive"
                    }
                    Btn {
                        kind: BtnKind::Primary,
                        icon: Some("download"),
                        onclick: move |_| {
                            app_share_dl.modal.set(Modal::Download {
                                title: "Download share".to_string(),
                                source: slink_dl.clone(),
                                is_dir: true,
                                is_share: true,
                            });
                        },
                        "Download share"
                    }
                } else {
                    Btn {
                        kind: BtnKind::Primary,
                        icon: Some("download"),
                        onclick: move |_| {
                            app_dl.modal.set(Modal::Download {
                                title: "Download file".to_string(),
                                source: path_dl.clone(),
                                is_dir: false,
                                is_share: false,
                            });
                        },
                        "Download"
                    }
                }
            },
            div { class: "preview-toolbar",
                div { class: "scale-ctl",
                    button {
                        class: "scale-btn",
                        onclick: move |_| {
                            let next = snap_zoom_step(display_pct, -1);
                            zoom_pct.set(Some(next));
                        },
                        "−"
                    }
                    span { class: "preview-zoom-val mono", "{zoom_label}" }
                    button {
                        class: "scale-btn",
                        onclick: move |_| {
                            let next = snap_zoom_step(display_pct, 1);
                            zoom_pct.set(Some(next));
                        },
                        "+"
                    }
                }
                button {
                    class: "th-pill",
                    onclick: move |_| {
                        zoom_pct.set(None);
                        pan.set((0.0, 0.0));
                    },
                    "Fit"
                }
                button {
                    class: "th-pill",
                    onclick: move |_| {
                        zoom_pct.set(Some(100));
                        pan.set((0.0, 0.0));
                    },
                    "100%"
                }
                if can_full_res {
                    button {
                        class: "{full_class}",
                        class: "u-btn-xs u-ml-auto",
                        onclick: move |_| app_full.set_preview_full_res(!full_res_pref),
                        "Full-res"
                    }
                    button {
                        class: "{keep_class}",
                        class: "u-btn-xs",
                        onclick: move |_| app_keep.set_preview_retain_view(!retain_view),
                        "Sticky zoom"
                    }
                } else {
                    button {
                        class: "{keep_class}",
                        class: "u-btn-xs u-ml-auto",
                        onclick: move |_| app_keep.set_preview_retain_view(!retain_view),
                        "Sticky zoom"
                    }
                }
                if total > 1 {
                    button {
                        class: "{film_class}",
                        class: "u-btn-xs",
                        onclick: move |_| app_film.set_preview_filmstrip(!show_filmstrip),
                        "Filmstrip"
                    }
                }
                button {
                    class: "{expand_class}",
                    class: "u-btn-xs",
                    onclick: move |_| app_expand.set_preview_expanded(!expanded),
                    "{expand_label}"
                }
                button {
                    class: "{os_fs_class}",
                    class: "u-btn-xs",
                    onclick: move |_| {
                        let next = crate::toggle_window_fullscreen(win_btn.as_ref());
                        os_fullscreen.set(next);
                        entered_os_fs.set(next);
                        if next && !expanded {
                            app_os_fs.set_preview_expanded(true);
                        }
                    },
                    "{os_fs_label}"
                }
            }
            div {
                class: "{stage_class}",
                ondoubleclick: move |_| {
                    if zoom_pct() == Some(100) {
                        zoom_pct.set(None);
                    } else {
                        zoom_pct.set(Some(100));
                    }
                    pan.set((0.0, 0.0));
                },
                onwheel: move |evt| {
                    evt.prevent_default();
                    let dy = evt.delta().strip_units().y;
                    if dy.abs() < 0.01 {
                        return;
                    }
                    let now = std::time::Instant::now();
                    if let Some(prev) = *last_wheel.peek()
                        && now.duration_since(prev) < std::time::Duration::from_millis(120)
                    {
                        return;
                    }
                    last_wheel.set(Some(now));
                    let next_pct = if dy > 0.0 {
                        snap_zoom_step(display_pct, 1)
                    } else {
                        snap_zoom_step(display_pct, -1)
                    };
                    let ep = evt.element_coordinates();
                    let cursor_rel = (ep.x - stage_w * 0.5, ep.y - stage_h * 0.5);
                    let (nx, ny) =
                        zoom_pan_to_cursor((pan_x, pan_y), cursor_rel, display_pct, next_pct as f64);
                    let (new_dw, new_dh) = match loaded_dims {
                        Some((nw, nh)) => (
                            nw as f64 * (next_pct as f64 / 100.0),
                            nh as f64 * (next_pct as f64 / 100.0),
                        ),
                        None => (
                            stage_w * (next_pct as f64 / 100.0),
                            stage_h * (next_pct as f64 / 100.0),
                        ),
                    };
                    zoom_pct.set(Some(next_pct));
                    pan.set(clamp_pan(nx, ny, new_dw, new_dh));
                },
                onpointerdown: move |evt| {
                    let pt = evt.client_coordinates();
                    drag.set(Some((pt.x, pt.y, pan_x, pan_y)));
                },
                onpointermove: move |evt| {
                    if let Some((sx, sy, px, py)) = *drag.peek() {
                        let pt = evt.client_coordinates();
                        pan.set(clamp_pan(
                            px + (pt.x - sx),
                            py + (pt.y - sy),
                            disp_w,
                            disp_h,
                        ));
                    }
                },
                onpointerup: move |_| drag.set(None),
                onpointerleave: move |_| drag.set(None),
                match &*loaded.read() {
                    None => rsx! {
                        div { class: "u-preview-loading",
                            Spinner { size: 24 }
                            span { class: "u-fs-12", "Loading preview…" }
                        }
                    },
                    Some(Ok(payload)) => {
                        if payload.tiles.len() == 1 {
                            let uri = &payload.tiles[0].uri;
                            rsx! {
                                img {
                                    class: "preview-img",
                                    style: "{img_style}",
                                    draggable: "false",
                                    src: "{uri}",
                                    alt: "{name}",
                                }
                            }
                        } else {
                            let (nw, nh) = payload.natural_dims.unwrap_or((1, 1));
                            let scale = if current_zoom.is_some() {
                                display_pct / 100.0
                            } else {
                                fit_pct / 100.0
                            };
                            let canvas_w = (nw as f64 * scale).round();
                            let canvas_h = (nh as f64 * scale).round();
                            let canvas_style = format!(
                                "position: relative; flex-shrink: 0; overflow: hidden; width: {canvas_w:.0}px; height: {canvas_h:.0}px; transform: translate({pan_x:.1}px, {pan_y:.1}px);"
                            );
                            rsx! {
                                div { style: "{canvas_style}",
                                    for tile in payload.tiles.iter() {
                                        {
                                            let left = (tile.x as f64 * scale).floor();
                                            let top = (tile.y as f64 * scale).floor();
                                            let right = ((tile.x + tile.w) as f64 * scale).ceil();
                                            let bottom = ((tile.y + tile.h) as f64 * scale).ceil();
                                            // 1px overlap on internal edges eliminates subpixel seams.
                                            let tw = (right - left) + if tile.x + tile.w < nw { 1.0 } else { 0.0 };
                                            let th = (bottom - top) + if tile.y + tile.h < nh { 1.0 } else { 0.0 };
                                            let tstyle = format!(
                                                "position: absolute; left: {left:.0}px; top: {top:.0}px; width: {tw:.0}px; height: {th:.0}px; max-width: none; max-height: none; border-radius: 0; object-fit: fill; display: block;"
                                            );
                                            rsx! {
                                                img {
                                                    class: "preview-img",
                                                    style: "{tstyle}",
                                                    draggable: "false",
                                                    src: "{tile.uri}",
                                                    alt: "",
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    },
                    Some(Err(err)) => rsx! {
                        div { class: "form-error u-m-0",
                            Icon { name: "alert", size: 15 }
                            span { "Preview unavailable: {err}" }
                        }
                    },
                }
            }
            if !os_fs_active || (use_full_res && dl_progress().is_some()) {
                div { class: "preview-dl-slot",
                    if use_full_res && let Some((got, total)) = dl_progress() {
                    {
                        let (frac, label) = if total > 0 {
                            let pct = ((got as f64 / total as f64) * 100.0).clamp(0.0, 100.0);
                            (
                                (got as f64 / total as f64).clamp(0.0, 1.0),
                                format!(
                                    "{} / {} ({pct:.0}%)",
                                    fmt::bytes(got),
                                    fmt::bytes(total)
                                ),
                            )
                        } else {
                            (0.0, fmt::bytes(got))
                        };
                        rsx! {
                            div { class: "preview-dl-bar",
                                Spinner { size: 13 }
                                div { class: "u-grow-120",
                                    crate::ui::Bar { frac, thin: true }
                                }
                                span { class: "mono u-meta-nowrap", "{label}" }
                            }
                        }
                    }
                }
            }
            }
            if show_filmstrip && total > 1 {
                div { class: "preview-filmstrip",
                    for (idx, it) in items.iter().enumerate() {
                        {
                            let is_active = idx == safe_idx;
                            let item_class = if is_active {
                                "preview-film-item active"
                            } else {
                                "preview-film-item"
                            };
                            let thumb_uri = app
                                .thumbs
                                .read()
                                .get(&it.preview_url)
                                .filter(|s| !s.is_empty())
                                .cloned();
                            let app_goto = app.clone();
                            let title_tip = it.name.clone();
                            rsx! {
                                button {
                                    class: "{item_class}",
                                    key: "{it.path}",
                                    title: "{title_tip}",
                                    onclick: move |_| app_goto.preview_goto(idx),
                                    if let Some(uri) = thumb_uri {
                                        img { src: "{uri}", alt: "" }
                                    } else {
                                        Icon { name: "image", size: 16 }
                                    }
                                }
                            }
                        }
                    }
                }
            }
            div { class: "kv",
                b { "Path" }
                span { class: "mono", "{fmt::middle(&path, 68)}" }
            }
            div { class: "kv",
                b { "Details" }
                span { "{fmt::bytes(size)} · {date_str}" }
                if let Some(d) = dims_label {
                    span { class: "mono", "· {d}" }
                }
                if is_video {
                    span { class: "badge sky", "Video preview" }
                }
                if let Some(exif) = &loaded_exif
                    && !exif.detailed_rows().is_empty()
                {
                    {
                        let exif_btn_class = if exif_detailed { "th-pill on" } else { "th-pill" };
                        let exif_btn_label = if exif_detailed {
                            "Hide EXIF"
                        } else {
                            "Detailed EXIF"
                        };
                        rsx! {
                            button {
                                class: "{exif_btn_class}",
                                class: "u-ml-auto",
                                onclick: move |_| app_exif.set_preview_exif_detailed(!exif_detailed),
                                "{exif_btn_label}"
                            }
                        }
                    }
                }
            }
            if let Some(exif) = loaded_exif {
                {
                    let summary = exif.summary_parts();
                    let detail_rows = exif.detailed_rows();
                    rsx! {
                        if !summary.is_empty() {
                            div { class: "kv preview-exif-summary",
                                b { "EXIF" }
                                span { class: "mono", "{summary.join(\" · \")}" }
                            }
                        }
                        if exif_detailed && !detail_rows.is_empty() {
                            div { class: "preview-exif",
                                for (k, v) in detail_rows {
                                    div { class: "preview-exif-row",
                                        span { class: "preview-exif-k", "{k}" }
                                        span { class: "preview-exif-v mono", "{v}" }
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

#[component]
fn DupesModal(dir: String, entries: Vec<Entry>) -> Element {
    let mut app = use_context::<App>();
    let mut busy = use_signal(|| false);

    // If the painted listing came from a pre-md5 cache, or may be capped at the Drive view's
    // 1000-entry window, fetch the full live listing so duplicates across the whole folder are
    // found at once.
    let needs_live = entries.len() >= 1000 || entries.iter().any(|e| !e.is_dir && e.md5.is_none());
    let dir_live = dir.clone();
    let app_live = app.clone();
    let entries_init = entries.clone();
    let loaded = use_resource(move || {
        let dir = dir_live.clone();
        let app = app_live.clone();
        let fallback = entries_init.clone();
        async move {
            if !needs_live {
                return Ok(fallback);
            }
            let Some(ops) = app.ops() else {
                return Ok(fallback);
            };
            ops.list(None, &dir, u32::MAX)
                .await
                .map_err(|e| e.to_string())
        }
    });

    let groups: Vec<DupeGroup> = match &*loaded.read() {
        Some(Ok(rows)) => find_dupes(rows),
        _ => Vec::new(),
    };
    let mut checked = use_signal(HashSet::<String>::new);
    let mut initialized = use_signal(|| false);
    if !initialized() && matches!(&*loaded.read(), Some(Ok(_))) {
        let mut init = HashSet::new();
        for g in &groups {
            for f in g.files.iter().skip(1) {
                init.insert(f.path.clone());
            }
        }
        checked.set(init);
        initialized.set(true);
    }

    let sel = checked.read().clone();
    let del_paths: Vec<String> = groups
        .iter()
        .flat_map(|g| g.files.iter())
        .filter(|f| sel.contains(&f.path))
        .map(|f| f.path.clone())
        .collect();
    let del_count = del_paths.len();
    let del_bytes: u64 = groups
        .iter()
        .flat_map(|g| g.files.iter())
        .filter(|f| sel.contains(&f.path))
        .map(|f| f.size)
        .sum();
    let any_all_deleted = groups
        .iter()
        .any(|g| g.files.iter().all(|f| sel.contains(&f.path)));

    let app_del = app.clone();
    let paths_del = del_paths.clone();

    rsx! {
        ModalShell {
            title: "Find duplicates".to_string(),
            wide: true,
            onclose: close(&app),
            footer: rsx! {
                Btn { kind: BtnKind::Ghost, onclick: move |_| app.modal.set(Modal::None), "Cancel" }
                Btn {
                    kind: BtnKind::Danger,
                    icon: Some("trash"),
                    busy: busy(),
                    disabled: del_count == 0,
                    onclick: move |_| {
                        let Some(ops) = app_del.ops() else { return };
                        busy.set(true);
                        let mut app = app_del.clone();
                        let paths = paths_del.clone();
                        spawn_forever(async move {
                            let result = ops.delete(None, &paths).await;
                            app.modal.set(Modal::None);
                            let gone = match &result {
                                Ok(report) => report.deleted.clone(),
                                Err(_) => Vec::new(),
                            };
                            match result {
                                Ok(report) if report.complete() => {
                                    app.ok("Duplicates removed", format!("{} file(s) deleted", report.deleted.len()));
                                }
                                Ok(report) => {
                                    let shown = report
                                        .failures
                                        .iter()
                                        .take(5)
                                        .map(|f| format!("{}: {}", f.path, f.reason))
                                        .collect::<Vec<_>>()
                                        .join("; ");
                                    let extra = report.failures.len().saturating_sub(5);
                                    let detail = if extra > 0 {
                                        format!("{shown}; and {extra} more")
                                    } else {
                                        shown
                                    };
                                    app.toast(
                                        crate::state::ToastKind::Error,
                                        "Some duplicates were not deleted",
                                        Some(detail),
                                    );
                                }
                                Err(e) => app.fail(&e),
                            }
                            app.bump_drive_until_gone(gone);
                            app.bump_trash();
                        });
                    },
                    "Delete {del_count} duplicate(s) ({fmt::bytes(del_bytes)})"
                }
            },
            div { class: "kv",
                b { "Folder" }
                span { class: "mono", "{dir}" }
            }
            match &*loaded.read() {
                None => rsx! {
                    div { class: "u-loading-row",
                        Spinner { size: 18 }
                        span { "Loading file hashes…" }
                    }
                },
                Some(Err(err)) => rsx! {
                    div { class: "form-error", Icon { name: "alert", size: 15 } span { "{err}" } }
                },
                Some(Ok(_)) if groups.is_empty() => rsx! {
                    div { class: "kv u-py-12",
                        "No duplicate files found in this folder (matched by exact size and hash)."
                    }
                },
                Some(Ok(_)) => rsx! {
                    div { class: "kv",
                        "{groups.len()} duplicate group(s) found by exact size + hash. Checked files will be deleted; unchecked files are kept."
                    }
                    if any_all_deleted {
                        div { class: "warn-box",
                            Icon { name: "alert", size: 16 }
                            span { "At least one group has every copy checked — uncheck one copy if you want to keep it." }
                        }
                    }
                    div { class: "dupe-list",
                        for (gi, g) in groups.iter().enumerate() {
                            div { class: "dupe-group", key: "{gi}",
                                div { class: "dupe-head",
                                    span { "Group {gi + 1} · {g.files.len()} copies" }
                                    span { class: "mono", "{fmt::bytes(g.size)} each" }
                                }
                                for f in g.files.iter() {
                                    {
                                        let is_del = sel.contains(&f.path);
                                        let p = f.path.clone();
                                        let date = f.mtime.map(fmt::date).unwrap_or_else(|| "—".to_string());
                                        rsx! {
                                            div { class: "dupe-row", key: "{f.path}",
                                                CheckBox {
                                                    checked: is_del,
                                                    ontoggle: Callback::new(move |_| {
                                                        let mut w = checked.write();
                                                        if w.contains(&p) {
                                                            w.remove(&p);
                                                        } else {
                                                            w.insert(p.clone());
                                                        }
                                                    }),
                                                }
                                                span { class: "dupe-name mono", "{fmt::middle(&f.name, 52)}" }
                                                span { class: "dupe-date", "{date}" }
                                                if is_del {
                                                    span { class: "badge coral", "delete" }
                                                } else {
                                                    span { class: "badge teal", "keep" }
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                },
            }
        }
    }
}

#[component]
fn TrashDeleteModal(fs_ids: Vec<u64>, names: Vec<String>) -> Element {
    let mut app = use_context::<App>();
    let mut busy = use_signal(|| false);
    let app_del = app.clone();
    let ids_del = fs_ids.clone();
    let n = fs_ids.len();

    rsx! {
        ModalShell {
            title: "Delete permanently".to_string(),
            onclose: close(&app),
            footer: rsx! {
                Btn { kind: BtnKind::Ghost, onclick: move |_| app.modal.set(Modal::None), "Cancel" }
                Btn {
                    kind: BtnKind::Danger,
                    icon: Some("trash"),
                    busy: busy(),
                    onclick: move |_| {
                        let Some(ops) = app_del.ops() else { return };
                        busy.set(true);
                        let app = app_del.clone();
                        let ids = ids_del.clone();
                        let mut app_close = app.clone();
                        spawn_forever(async move {
                            let result = ops.trash_delete(None, &ids).await;
                            app_close.modal.set(Modal::None);
                            match result {
                                Ok(report) => {
                                    app.ok(
                                        "Deleted permanently",
                                        format!("{} item(s) removed from trash", report.deleted.len()),
                                    );
                                    app.bump_trash();
                                }
                                Err(e) => app.fail(&e),
                            }
                        });
                    },
                    "Delete permanently"
                }
            },
            div { class: "kv", "This permanently removes {n} item(s) from the recycle bin and cannot be undone." }
            div { class: "del-list",
                for (i, nm) in names.iter().enumerate() {
                    div { class: "del-item", key: "{i}-{nm}", "{nm}" }
                }
            }
        }
    }
}

#[component]
fn TrashClearModal() -> Element {
    let mut app = use_context::<App>();
    let mut busy = use_signal(|| false);
    let app_clear = app.clone();

    rsx! {
        ModalShell {
            title: "Empty trash".to_string(),
            onclose: close(&app),
            footer: rsx! {
                Btn { kind: BtnKind::Ghost, onclick: move |_| app.modal.set(Modal::None), "Cancel" }
                Btn {
                    kind: BtnKind::Danger,
                    icon: Some("trash"),
                    busy: busy(),
                    onclick: move |_| {
                        let Some(ops) = app_clear.ops() else { return };
                        busy.set(true);
                        let app = app_clear.clone();
                        let mut app_close = app.clone();
                        spawn_forever(async move {
                            let result = ops.trash_clear(None).await;
                            app_close.modal.set(Modal::None);
                            match result {
                                Ok(_) => {
                                    app.ok("Trash emptied", "All recycle bin items deleted permanently");
                                    app.bump_trash();
                                }
                                Err(e) => app.fail(&e),
                            }
                        });
                    },
                    "Empty trash"
                }
            },
            div { class: "warn-box",
                Icon { name: "alert", size: 16 }
                span { "Every item in the recycle bin will be permanently deleted. This cannot be undone." }
            }
        }
    }
}

#[component]
fn ShareCancelModal(share_ids: Vec<u64>, names: Vec<String>) -> Element {
    let mut app = use_context::<App>();
    let mut busy = use_signal(|| false);
    let app_cancel = app.clone();
    let ids_cancel = share_ids.clone();
    let n = share_ids.len();

    rsx! {
        ModalShell {
            title: "Cancel share link".to_string(),
            onclose: close(&app),
            footer: rsx! {
                Btn { kind: BtnKind::Ghost, onclick: move |_| app.modal.set(Modal::None), "Cancel" }
                Btn {
                    kind: BtnKind::Danger,
                    icon: Some("x"),
                    busy: busy(),
                    onclick: move |_| {
                        let Some(ops) = app_cancel.ops() else { return };
                        busy.set(true);
                        let app = app_cancel.clone();
                        let ids = ids_cancel.clone();
                        let mut app_close = app.clone();
                        spawn_forever(async move {
                            let result = ops.share_cancel(None, &ids).await;
                            app_close.modal.set(Modal::None);
                            match result {
                                Ok(report) => {
                                    app.ok(
                                        "Share cancelled",
                                        format!("{} share link(s) revoked", report.cancelled.len()),
                                    );
                                    app.bump_shares();
                                }
                                Err(e) => app.fail(&e),
                            }
                        });
                    },
                    "Revoke link"
                }
            },
            div { class: "kv", "Recipients will no longer be able to open {n} revoked share link(s)." }
            div { class: "del-list",
                for (i, nm) in names.iter().enumerate() {
                    div { class: "del-item", key: "{i}-{nm}", "{nm}" }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::knob;

    #[test]
    fn a_blank_knob_keeps_the_default() {
        assert_eq!(knob("", 4), 4);
        assert_eq!(knob("   ", 4), 4);
    }

    #[test]
    fn garbage_in_a_knob_keeps_the_default() {
        assert_eq!(knob("many", 4), 4);
        assert_eq!(knob("-2", 4), 4);
        assert_eq!(knob("4.5", 1), 1);
    }

    #[test]
    fn a_zero_knob_clamps_to_one() {
        assert_eq!(knob("0", 4), 1);
    }

    #[test]
    fn a_typed_number_is_taken() {
        assert_eq!(knob("8", 4), 8);
    }

    #[test]
    fn a_whitespace_padded_number_still_parses() {
        assert_eq!(knob("  8  ", 4), 8);
    }

    #[test]
    fn zoom_snaps_across_breakpoints_and_clamps() {
        assert_eq!(super::snap_zoom_step(25.0, -1), 25);
        assert_eq!(super::snap_zoom_step(400.0, 1), 400);
        assert_eq!(super::snap_zoom_step(62.0, 1), 75);
        assert_eq!(super::snap_zoom_step(62.0, -1), 50);
        assert_eq!(super::snap_zoom_step(100.0, 1), 150);
        assert_eq!(super::snap_zoom_step(100.0, -1), 75);
    }

    #[test]
    fn effective_fit_pct_never_upscales_and_respects_aspect() {
        assert!((super::effective_fit_pct(200, 100, 560.0, 420.0) - 100.0).abs() < 0.01);
        assert!((super::effective_fit_pct(1120, 400, 560.0, 420.0) - 50.0).abs() < 0.01);
        assert!((super::effective_fit_pct(400, 840, 560.0, 420.0) - 50.0).abs() < 0.01);
    }

    #[test]
    fn preview_step_index_clamps_without_wrapping() {
        assert_eq!(crate::state::preview_step_index(0, 0, 1), 0);
        assert_eq!(crate::state::preview_step_index(0, 3, -1), 0);
        assert_eq!(crate::state::preview_step_index(0, 3, 1), 1);
        assert_eq!(crate::state::preview_step_index(2, 3, 1), 2);
        assert_eq!(crate::state::preview_step_index(2, 3, -1), 1);
    }

    #[test]
    fn clamp_pan_caps_image_edge_at_stage_center() {
        assert_eq!(super::clamp_pan(0.0, 0.0, 400.0, 300.0), (0.0, 0.0));
        assert_eq!(
            super::clamp_pan(500.0, -500.0, 400.0, 300.0),
            (200.0, -150.0)
        );
        assert_eq!(
            super::clamp_pan(-250.0, 120.0, 400.0, 300.0),
            (-200.0, 120.0)
        );
    }

    #[test]
    fn zoom_pan_to_cursor_keeps_hovered_point_anchored() {
        // Zooming around center leaves pan unchanged at (0, 0).
        assert_eq!(
            super::zoom_pan_to_cursor((0.0, 0.0), (0.0, 0.0), 100.0, 200.0),
            (0.0, 0.0)
        );
        // Cursor 50px right of center, doubling zoom shifts pan -50px so that point stays under cursor.
        let (px, py) = super::zoom_pan_to_cursor((0.0, 0.0), (50.0, -20.0), 100.0, 200.0);
        assert!((px - (-50.0)).abs() < 0.01);
        assert!((py - 20.0).abs() < 0.01);
    }

    #[test]
    fn prune_preview_cache_evicts_oldest_files_first() {
        let dir = std::env::temp_dir().join(format!(
            "terabox-prune-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let b1 = dir.join("old");
        let b2 = dir.join("new");
        std::fs::create_dir_all(&b1).unwrap();
        std::fs::create_dir_all(&b2).unwrap();
        std::fs::write(b1.join("a.jpg"), vec![0u8; 60]).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(b2.join("b.jpg"), vec![0u8; 60]).unwrap();

        super::prune_preview_cache_in(&dir, 80);
        assert!(!b1.join("a.jpg").exists(), "oldest file should be evicted");
        assert!(b2.join("b.jpg").exists(), "newest file should remain");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn compute_tile_rects_splits_24mp_and_45mp_within_2048_tiles() {
        let r24 = super::compute_tile_rects(4000, 6000, 2048);
        assert_eq!(r24.len(), 6); // 2 cols x 3 rows
        assert!(r24.iter().all(|&(_, _, w, h)| w <= 2048 && h <= 2048));
        assert_eq!(
            r24.iter()
                .map(|&(_, _, w, h)| (w as u64) * (h as u64))
                .sum::<u64>(),
            4000 * 6000
        );

        let r45 = super::compute_tile_rects(8256, 5504, 2048);
        assert_eq!(r45.len(), 15); // 5 cols x 3 rows
        assert!(r45.iter().all(|&(_, _, w, h)| w <= 2048 && h <= 2048));
        assert_eq!(
            r45.iter()
                .map(|&(_, _, w, h)| (w as u64) * (h as u64))
                .sum::<u64>(),
            8256 * 5504
        );
    }

    #[test]
    fn image_dims_from_data_uri_reads_png_header() {
        use base64::Engine;
        let img = image::RgbaImage::new(13, 7);
        let mut buf = Vec::new();
        image::DynamicImage::ImageRgba8(img)
            .write_to(&mut std::io::Cursor::new(&mut buf), image::ImageFormat::Png)
            .expect("encode png");
        let uri = format!(
            "data:image/png;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(&buf)
        );
        assert_eq!(super::image_dims_from_data_uri(&uri), Some((13, 7)));
        assert_eq!(super::image_dims_from_data_uri("not-a-uri"), None);
    }
}
