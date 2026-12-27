//! Recycle bin view: list deleted files and folders, restore to their original path,
//! delete permanently, or empty the recycle bin.

use dioxus_native::prelude::*;
use terabox_core::error::TeraBoxError;
use terabox_core::ops::TrashEntry;

use crate::fmt;
use crate::state::{App, Modal, View};
use crate::ui::{Btn, BtnKind, CheckBox, Empty, Icon, IconBtn, SkeletonRows, Spinner};

#[derive(Clone)]
enum TrashLoad {
    Waiting,
    Ready(Vec<TrashEntry>),
    Error(String, Option<String>, bool),
}

#[component]
pub fn TrashView() -> Element {
    let app = use_context::<App>();
    let mut selection = use_signal(Vec::<u64>::new);
    let mut busy_restore = use_signal(|| false);
    let mut refreshing = use_signal(|| false);

    let epoch = app.trash_epoch;
    let ops_sig = app.ops;
    let load = use_resource(move || async move {
        let _epoch = epoch();
        let Some(ops) = ops_sig() else {
            refreshing.set(false);
            return TrashLoad::Waiting;
        };
        refreshing.set(true);
        let res = ops.trash_list(None, 500).await;
        refreshing.set(false);
        match res {
            Ok(entries) => {
                selection
                    .write()
                    .retain(|id| entries.iter().any(|e| e.fs_id == *id));
                TrashLoad::Ready(entries)
            }
            Err(e) => {
                let auth = matches!(
                    e,
                    TeraBoxError::AuthRequired
                        | TeraBoxError::NoActiveAccount(_)
                        | TeraBoxError::AuthExpired
                );
                TrashLoad::Error(e.to_string(), e.hint().map(str::to_string), auth)
            }
        }
    });

    let current = load.read().clone();
    let rows: Vec<TrashEntry> = match &current {
        Some(TrashLoad::Ready(entries)) => entries.clone(),
        _ => Vec::new(),
    };
    let has_items = !rows.is_empty();
    let is_loading = refreshing() || matches!(current, None | Some(TrashLoad::Waiting));
    let selected = selection.read().clone();
    let all_ids: Vec<u64> = rows.iter().map(|e| e.fs_id).collect();
    let all_selected = has_items && rows.iter().all(|e| selected.contains(&e.fs_id));

    let app_refresh = app.clone();
    let mut app_clear = app.clone();
    let app_restore = app.clone();
    let mut app_del_sel = app.clone();
    let sel_restore = selected.clone();
    let sel_del = selected.clone();
    let sel_names: Vec<String> = rows
        .iter()
        .filter(|e| selected.contains(&e.fs_id))
        .map(|e| e.name.clone())
        .collect();

    rsx! {
        div { class: "view-head",
            div {
                div { class: "view-title", "Trash" }
                div { class: "view-sub", "Deleted files and folders — restore to their original path or delete permanently" }
            }
            div { class: "head-actions",
                Btn {
                    kind: BtnKind::Ghost,
                    small: true,
                    icon: Some("refresh"),
                    busy: refreshing(),
                    onclick: move |_| app_refresh.bump_trash(),
                    "Refresh"
                }
                Btn {
                    kind: BtnKind::Danger,
                    small: true,
                    icon: Some("trash"),
                    disabled: !has_items || is_loading,
                    onclick: move |_| app_clear.modal.set(Modal::TrashClear),
                    "Empty trash"
                }
            }
        }
        if selected.is_empty() {
            div { class: "selbar idle",
                if is_loading {
                    span { class: "selbar-loading",
                        Spinner { size: 13 }
                        span { "Loading recycle bin…" }
                    }
                } else {
                    span { class: "selbar-hint", "Select items to restore or delete permanently · {rows.len()} item(s)" }
                }
                div { class: "selbar-actions",
                    if has_items {
                        Btn {
                            kind: BtnKind::Ghost,
                            small: true,
                            onclick: move |_| selection.set(all_ids.clone()),
                            "Select all"
                        }
                    }
                }
            }
        } else {
            div { class: "selbar",
                span { class: "selbar-count", "{selected.len()} selected" }
                div { class: "selbar-actions",
                    Btn {
                        kind: BtnKind::Primary,
                        small: true,
                        icon: Some("rotate-ccw"),
                        busy: busy_restore(),
                        onclick: move |_| {
                            let Some(ops) = app_restore.ops() else { return };
                            let ids = sel_restore.clone();
                            busy_restore.set(true);
                            let app = app_restore.clone();
                            spawn(async move {
                                let res = ops.trash_restore(None, &ids).await;
                                busy_restore.set(false);
                                match res {
                                    Ok(rep) => {
                                        app.ok(
                                            "Restored",
                                            format!("{} item(s) restored to Drive", rep.restored.len()),
                                        );
                                        selection.write().retain(|id| !ids.contains(id));
                                        app.bump_trash();
                                        app.bump_drive_after_delete();
                                    }
                                    Err(e) => app.fail(&e),
                                }
                            });
                        },
                        "Restore"
                    }
                    Btn {
                        kind: BtnKind::Danger,
                        small: true,
                        icon: Some("trash"),
                        onclick: move |_| {
                            app_del_sel.modal.set(Modal::TrashDelete {
                                fs_ids: sel_del.clone(),
                                names: sel_names.clone(),
                            });
                        },
                        "Delete permanently"
                    }
                    Btn {
                        kind: BtnKind::Ghost,
                        small: true,
                        onclick: move |_| selection.write().clear(),
                        "Clear"
                    }
                }
            }
        }

        div { class: "view-body flush",
            match current {
                None | Some(TrashLoad::Waiting) => rsx! {
                    div { class: "table-wrap",
                        SkeletonRows { n: 8 }
                    }
                },
                Some(TrashLoad::Error(msg, hint, auth)) => {
                    let mut app_err = app.clone();
                    let sub = match hint {
                        Some(h) => format!("{msg} — {h}"),
                        None => msg,
                    };
                    rsx! {
                        div { class: "view-body",
                            Empty {
                                icon: "alert",
                                title: "Couldn't load recycle bin".to_string(),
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
                                        onclick: move |_| app_err.bump_trash(),
                                        "Retry"
                                    }
                                }
                            }
                        }
                    }
                }
                Some(TrashLoad::Ready(items)) if items.is_empty() => rsx! {
                    div { class: "view-body",
                        Empty {
                            icon: "trash",
                            title: "Trash is empty".to_string(),
                            sub: "Deleted files and folders appear here until restored or permanently removed.".to_string(),
                        }
                    }
                },
                Some(TrashLoad::Ready(items)) => {
                    let toggle_all_ids: Vec<u64> = items.iter().map(|e| e.fs_id).collect();
                    rsx! {
                        div { class: "table-wrap",
                            div { class: "thead",
                                span { class: "c-check",
                                    CheckBox {
                                        checked: all_selected,
                                        ontoggle: Callback::new(move |checked| {
                                            if checked {
                                                selection.set(toggle_all_ids.clone());
                                            } else {
                                                selection.write().clear();
                                            }
                                        }),
                                    }
                                }
                                span { class: "c-name", "Name / Original path" }
                                span { class: "c-size", "Size" }
                                span { style: "width: 96px; min-width: 96px; text-align: right", "Expires" }
                                span { class: "c-date", "Deleted" }
                                span { class: "c-actions" }
                            }
                            for entry in items.iter() {
                                {
                                    let fs_id = entry.fs_id;
                                    let is_sel = selected.contains(&fs_id);
                                    let row_cls = if is_sel { "row selected" } else { "row" };
                                    let icon_name = if entry.is_dir {
                                        "folder"
                                    } else {
                                        match fmt::file_kind(&entry.name) {
                                            "media" => "film",
                                            "archive" => "archive",
                                            _ => "file",
                                        }
                                    };
                                    let icon_cls = if entry.is_dir {
                                        "folder"
                                    } else {
                                        fmt::file_kind(&entry.name)
                                    };
                                    let size_str = if entry.is_dir {
                                        "d".to_string()
                                    } else {
                                        fmt::bytes(entry.size)
                                    };
                                    let date_str = entry
                                        .deleted_at
                                        .map(fmt::date)
                                        .unwrap_or_else(|| "—".to_string());
                                    let left_info = entry.left_days.map(|d| {
                                        let badge_cls = if d <= 3 {
                                            "badge coral"
                                        } else if d <= 7 {
                                            "badge amber"
                                        } else {
                                            "badge"
                                        };
                                        (badge_cls, format!("{d}d left"))
                                    });
                                    let orig_path = if entry.path.is_empty() {
                                        format!("#{}", entry.fs_id)
                                    } else {
                                        fmt::middle(&entry.path, 68)
                                    };
                                    let app_row_res = app.clone();
                                    let mut app_row_del = app.clone();
                                    let name_row_res = entry.name.clone();
                                    let name_row_del = entry.name.clone();
                                    rsx! {
                                        div {
                                            class: "{row_cls}",
                                            key: "{fs_id}",
                                            onclick: move |_| {
                                                let mut w = selection.write();
                                                if let Some(pos) = w.iter().position(|x| *x == fs_id) {
                                                    w.remove(pos);
                                                } else {
                                                    w.push(fs_id);
                                                }
                                            },
                                            span { class: "c-check",
                                                CheckBox {
                                                    checked: is_sel,
                                                    ontoggle: Callback::new(move |checked| {
                                                        let mut w = selection.write();
                                                        if checked {
                                                            if !w.contains(&fs_id) {
                                                                w.push(fs_id);
                                                            }
                                                        } else {
                                                            w.retain(|x| *x != fs_id);
                                                        }
                                                    }),
                                                }
                                            }
                                            span { class: "c-name",
                                                span { class: "ficon {icon_cls}", Icon { name: icon_name, size: 16 } }
                                                div { style: "min-width: 0; flex: 1",
                                                    div { class: "nm", "{entry.name}" }
                                                    div { class: "hist-sub", style: "overflow: hidden; white-space: nowrap", "{orig_path}" }
                                                }
                                            }
                                            span { class: "c-size", "{size_str}" }
                                            span { style: "width: 96px; min-width: 96px; display: flex; justify-content: flex-end",
                                                if let Some((b_cls, b_txt)) = left_info {
                                                    span { class: "{b_cls}", "{b_txt}" }
                                                } else {
                                                    span { style: "color: var(--faint); font-family: var(--mono); font-size: 11px", "—" }
                                                }
                                            }
                                            span { class: "c-date", "{date_str}" }
                                            span { class: "c-actions",
                                                IconBtn {
                                                    icon: "rotate-ccw",
                                                    onclick: move |evt: MouseEvent| {
                                                        evt.stop_propagation();
                                                        let Some(ops) = app_row_res.ops() else { return };
                                                        let app = app_row_res.clone();
                                                        let item_name = name_row_res.clone();
                                                        spawn(async move {
                                                            match ops.trash_restore(None, &[fs_id]).await {
                                                                Ok(_) => {
                                                                    app.ok("Restored", format!("{item_name} restored to Drive"));
                                                                    selection.write().retain(|x| *x != fs_id);
                                                                    app.bump_trash();
                                                                    app.bump_drive_after_delete();
                                                                }
                                                                Err(e) => app.fail(&e),
                                                            }
                                                        });
                                                    },
                                                }
                                                IconBtn {
                                                    icon: "trash",
                                                    danger: true,
                                                    onclick: move |evt: MouseEvent| {
                                                        evt.stop_propagation();
                                                        app_row_del.modal.set(Modal::TrashDelete {
                                                            fs_ids: vec![fs_id],
                                                            names: vec![name_row_del.clone()],
                                                        });
                                                    },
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
    }
}
