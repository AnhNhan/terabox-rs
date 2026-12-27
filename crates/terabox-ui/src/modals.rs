//! Every parameterised or destructive action, behind one host. Modals own their draft state;
//! starting a transfer closes the modal and jumps to Transfers, where the run is live.

use std::collections::HashSet;
use std::path::PathBuf;
use std::time::Duration;

use dioxus_native::prelude::dioxus_core::spawn_forever;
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
        Modal::Preview {
            name,
            path,
            size,
            mtime,
            preview_url,
            is_video,
            share_link,
        } => rsx! { PreviewModal { name, path, size, mtime, preview_url, is_video, share_link } },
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
                div { style: "height: 12px" }
                div { class: "warn-box",
                    Icon { name: "alert", size: 16 }
                    span { "This is the drive root — every file in the account will be pulled." }
                }
                Check { checked: root_ok, label: "I understand this downloads the entire drive".to_string() }
            }
            div { style: "height: 12px" }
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
                    div { class: "field-hint", style: "color: var(--coral)", "The service accepts exactly 4 letters or digits." }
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
                div { class: "kv", style: "margin-top: 10px", "No partials match this filter." }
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

#[component]
fn PreviewModal(
    name: String,
    path: String,
    size: u64,
    mtime: Option<u64>,
    preview_url: String,
    is_video: bool,
    #[props(default)] share_link: Option<String>,
) -> Element {
    let mut app = use_context::<App>();
    let mut app_dl = app.clone();
    let mut app_save = app.clone();
    let mut app_share_dl = app.clone();
    let path_dl = path.clone();
    let has_share = share_link.is_some();
    let slink_save = share_link.clone().unwrap_or_default();
    let slink_dl = share_link.unwrap_or_default();
    let name_save = name.clone();

    let url = preview_url.clone();
    let app_fetch = app.clone();
    let loaded = use_resource(move || {
        let url = url.clone();
        let app = app_fetch.clone();
        async move {
            if let Some(hit) = app.thumbs.peek().get(&url).cloned() {
                return Ok(hit);
            }
            let Some(ops) = app.ops() else {
                return Err("Client not ready".to_string());
            };
            match ops.fetch_thumbnail(&url).await {
                Ok(uri) => {
                    app.insert_thumb(url, uri.clone());
                    Ok(uri)
                }
                Err(e) => Err(e.to_string()),
            }
        }
    });

    let date_str = mtime.map(fmt::date).unwrap_or_else(|| "—".to_string());

    rsx! {
        ModalShell {
            title: fmt::middle(&name, 56),
            wide: true,
            onclose: close(&app),
            footer: rsx! {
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
            div { class: "preview-stage",
                match &*loaded.read() {
                    None => rsx! {
                        div { style: "display: flex; flex-direction: column; align-items: center; gap: 10px; padding: 48px 0; color: var(--muted)",
                            Spinner { size: 24 }
                            span { style: "font-size: 12px", "Loading preview…" }
                        }
                    },
                    Some(Ok(uri)) => rsx! {
                        img { class: "preview-img", src: "{uri}", alt: "{name}" }
                    },
                    Some(Err(err)) => rsx! {
                        div { class: "form-error", style: "margin: 0",
                            Icon { name: "alert", size: 15 }
                            span { "Preview unavailable: {err}" }
                        }
                    },
                }
            }
            div { class: "kv",
                b { "Path" }
                span { class: "mono", "{fmt::middle(&path, 68)}" }
            }
            div { class: "kv",
                b { "Details" }
                span { "{fmt::bytes(size)} · {date_str}" }
                if is_video {
                    span { class: "badge sky", "Video preview" }
                }
            }
        }
    }
}

#[component]
fn DupesModal(dir: String, entries: Vec<Entry>) -> Element {
    let mut app = use_context::<App>();
    let mut busy = use_signal(|| false);

    // If the painted listing came from a pre-md5 cache, fetch a live listing once so hashes exist.
    let needs_live = entries.iter().any(|e| !e.is_dir && e.md5.is_none());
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
            ops.list(None, &dir, 1000).await.map_err(|e| e.to_string())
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
                                    app.toast(
                                        crate::state::ToastKind::Error,
                                        "Some duplicates were not deleted",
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
                    "Delete {del_count} duplicate(s) ({fmt::bytes(del_bytes)})"
                }
            },
            div { class: "kv",
                b { "Folder" }
                span { class: "mono", "{dir}" }
            }
            match &*loaded.read() {
                None => rsx! {
                    div { style: "display: flex; align-items: center; gap: 10px; padding: 24px 0; color: var(--muted)",
                        Spinner { size: 18 }
                        span { "Loading file hashes…" }
                    }
                },
                Some(Err(err)) => rsx! {
                    div { class: "form-error", Icon { name: "alert", size: 15 } span { "{err}" } }
                },
                Some(Ok(_)) if groups.is_empty() => rsx! {
                    div { class: "kv", style: "padding: 12px 0",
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
}
