//! Transfers: the live runs fed by the core event stream, the session's finished history,
//! and the on-disk inventory of partials a killed run left behind — with the same
//! plan-then-prune cleanup the CLI has.

use std::collections::{HashMap, HashSet, VecDeque};
use std::time::UNIX_EPOCH;

use dioxus_native::prelude::*;
use terabox_core::transfer::{Direction, Job, SourceKind, State};

use crate::fmt;
use crate::opsx;
use crate::state::{
    App, Modal, OpKind, OpRun, RowStatus, RunSummary, SlotEntry, TransferRow, TransferState,
};
use crate::thumbs;
use crate::ui::{Bar, Btn, BtnKind, Empty, Icon, IconBtn, Spinner};

#[component]
pub fn TransfersView() -> Element {
    let app = use_context::<App>();
    let st = app.transfers.read().clone();
    let active_targets: HashSet<String> = st
        .ops
        .iter()
        .flat_map(|op| op.rows.iter())
        .filter(|r| matches!(r.status, RowStatus::Active))
        .map(|r| r.path.clone())
        .collect();

    let epoch = app.inv_epoch;
    let ops_sig = app.ops;
    let inventory = use_resource(move || async move {
        let _epoch = epoch();
        ops_sig().map(|ops| ops.transfers()).unwrap_or_default()
    });
    let jobs: Vec<Job> = inventory.read().clone().unwrap_or_default();

    let mut app_clean = app.clone();
    let mut app_clear = app.clone();
    let app_hist_thumbs = app.clone();
    use_effect(move || {
        let paths: Vec<String> = {
            let st = app_hist_thumbs.transfers.read();
            st.ops
                .iter()
                .flat_map(|o| o.preview_paths.iter().cloned())
                .chain(
                    st.history
                        .iter()
                        .flat_map(|s| s.thumb_paths.iter().cloned()),
                )
                .collect()
        };
        thumbs::enqueue_local_thumbs(&app_hist_thumbs, paths);
    });
    let nothing = st.ops.is_empty() && st.history.is_empty() && jobs.is_empty();

    rsx! {
        div { class: "view-head",
            div {
                div { class: "view-title", "Transfers" }
                div { class: "view-sub", "Live runs, this session's results, and partials left on disk" }
            }
            div { class: "head-actions",
                if !st.history.is_empty() {
                    Btn {
                        kind: BtnKind::Ghost,
                        small: true,
                        onclick: move |_| app_clear.transfers.write().history.clear(),
                        "Clear finished"
                    }
                }
            }
        }
        div { class: "view-body",
            if nothing {
                Empty {
                    icon: "transfers",
                    title: "No transfers yet".to_string(),
                    sub: "Downloads and uploads appear here with live progress, speed, and an honest ETA.".to_string(),
                }
            }

            if !st.ops.is_empty() {
                div { class: "section-title", "Running" span { class: "section-rule" } }
                GlobalStatsBar { st: st.clone() }
                for op in st.ops.clone() {
                    OpCard { key: "{op.id}", op }
                }
            }

            if !st.history.is_empty() {
                div { class: "section-title", "Finished this session" span { class: "section-rule" } }
                for summary in st.history.clone() {
                    HistRow { key: "{summary.id}", summary }
                }
            }

            div { class: "section-title",
                "Unfinished on disk"
                span { class: "section-rule" }
                {
                    let mut app = app.clone();
                    rsx! {
                        Btn {
                            kind: BtnKind::Ghost,
                            small: true,
                            icon: Some("refresh"),
                            onclick: move |_| *app.inv_epoch.write() += 1,
                            "Refresh"
                        }
                    }
                }
                Btn {
                    small: true,
                    icon: Some("trash"),
                    disabled: jobs.is_empty(),
                    onclick: move |_| app_clean.modal.set(Modal::Clean),
                    "Clean up…"
                }
            }
            if jobs.is_empty() {
                div { class: "empty-sub", style: "padding: 4px 2px 12px 2px",
                    "A killed run leaves its bytes here. Resume re-runs the download the manifest remembers; re-running the same command resumes any partial."
                }
            } else {
                div { class: "thead",
                    span { class: "c-name", "Target" }
                    span { class: "c-size", "Present" }
                    span { class: "c-size", "Expected" }
                    span { style: "width: 130px; min-width: 130px; text-align: right", "State" }
                    span { style: "width: 90px; min-width: 90px; text-align: right", "Last byte" }
                    span { style: "width: 130px; min-width: 130px" }
                }
                for job in jobs {
                    {
                        let icon_name = if job.direction == Direction::Upload {
                            "upload"
                        } else {
                            "file"
                        };
                        let word = if job.direction == Direction::Upload
                            && job.state == State::WillRefetch
                        {
                            "will re-upload"
                        } else {
                            state_word(job.state)
                        };
                        let label = if job.direction == Direction::Upload {
                            match (&job.local, &job.target) {
                                (Some(local), Some(target)) => fmt::middle(
                                    &format!("{} → {}", local.display(), target.display()),
                                    64,
                                ),
                                (None, Some(target)) => {
                                    fmt::middle(&target.display().to_string(), 64)
                                }
                                _ => format!("unclaimed · {}", job.key),
                            }
                        } else {
                            job.target
                                .as_ref()
                                .map(|p| fmt::middle(&p.display().to_string(), 64))
                                .unwrap_or_else(|| format!("unclaimed · {}", job.key))
                        };
                        let badge_cls = state_badge(job.state);
                        let age_label = job
                            .age_secs
                            .map(fmt::age)
                            .unwrap_or_else(|| "undated".to_string());
                        let is_active = if job.direction == Direction::Upload {
                            job.local
                                .as_ref()
                                .is_some_and(|p| active_targets.contains(&p.display().to_string()))
                                || job.target.as_ref().is_some_and(|p| {
                                    active_targets.contains(&p.display().to_string())
                                })
                        } else {
                            job.target
                                .as_ref()
                                .is_some_and(|p| active_targets.contains(&p.display().to_string()))
                        };
                        // Only a manifest that remembers its source can be resumed by name;
                        // an old or unclaimed partial says so and offers no guess.
                        // One-time invoker tickets (`terabox://transfer/?seq=…`) cannot be
                        // re-resolved via `get_share_with_password`, so only share URLs/codes
                        // and drive paths offer the per-row Resume button here.
                        let pull_eligible = job.direction == Direction::Download
                            && !is_active
                            && matches!(job.state, State::Resumable | State::ReadyToFinish)
                            && job
                                .source
                                .as_ref()
                                .is_some_and(|s| !s.path.starts_with("terabox://transfer/"))
                            && job.target.is_some();
                        let push_eligible = job.direction == Direction::Upload
                            && !is_active
                            && job.state == State::Resumable
                            && job.local.is_some()
                            && job.target.is_some();
                        let app_del = app.clone();
                        let key_del = job.key.clone();
                        let app_pull = app.clone();
                        let pull_src = job.source.clone();
                        let pull_dest = job
                            .target
                            .as_ref()
                            .and_then(|t| t.parent().map(|p| p.to_path_buf()))
                            .unwrap_or_else(|| opsx::default_download_dir_for(&app));
                        let app_push = app.clone();
                        let push_local = job.local.clone();
                        let push_dest = job
                            .target
                            .as_ref()
                            .map(|t| fmt::parent(&t.to_string_lossy()))
                            .unwrap_or_else(|| "/".to_string());
                        rsx! {
                            div { class: "row", key: "{job.key}", style: "cursor: default",
                                span { class: "c-name",
                                    span { class: "ficon file", Icon { name: icon_name, size: 15 } }
                                    span { class: "nm mono", style: "font-size: 12px", "{label}" }
                                }
                                span { class: "c-size", "{fmt::bytes(job.bytes_present)}" }
                                span { class: "c-size", {job.expected.map(fmt::bytes).unwrap_or_else(|| "—".to_string())} }
                                span { style: "width: 130px; min-width: 130px; display: flex; justify-content: flex-end",
                                    span { class: "badge {badge_cls}", "{word}" }
                                }
                                span { style: "width: 90px; min-width: 90px; text-align: right; font-family: var(--mono); font-size: 11px; color: var(--faint)",
                                    "{age_label}"
                                }
                                span { style: "width: 130px; min-width: 130px; display: flex; align-items: center; justify-content: flex-end; gap: 6px",
                                    if pull_eligible {
                                        if let Some(src) = pull_src {
                                            Btn {
                                                small: true,
                                                icon: Some("refresh"),
                                                onclick: move |_| {
                                                    opsx::download(
                                                        &app_pull,
                                                        src.path.clone(),
                                                        src.recursive,
                                                        matches!(src.kind, SourceKind::Share),
                                                        pull_dest.clone(),
                                                        false,
                                                        false,
                                                    );
                                                },
                                                "Resume"
                                            }
                                        }
                                    }
                                    if push_eligible {
                                        if let Some(local) = push_local {
                                            Btn {
                                                small: true,
                                                icon: Some("refresh"),
                                                onclick: move |_| {
                                                    opsx::upload(
                                                        &app_push,
                                                        vec![local.clone()],
                                                        push_dest.clone(),
                                                        false,
                                                    );
                                                },
                                                "Resume"
                                            }
                                        }
                                    }
                                    if !is_active {
                                        IconBtn {
                                            icon: "trash",
                                            danger: true,
                                            onclick: move |_| opsx::prune(&app_del, vec![key_del.clone()]),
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

fn state_word(s: State) -> &'static str {
    match s {
        State::Resumable => "resumable",
        State::WillRefetch => "will refetch",
        State::ReadyToFinish => "ready to finish",
        State::Orphaned => "orphaned",
        State::Unclaimed => "unclaimed",
    }
}

fn state_badge(s: State) -> &'static str {
    match s {
        State::Resumable | State::ReadyToFinish => "teal",
        State::WillRefetch | State::Orphaned => "coral",
        State::Unclaimed => "",
    }
}

fn sparkline_paths(samples: &VecDeque<f64>, width: f64, height: f64) -> Option<(String, String)> {
    let valid: Vec<f64> = samples
        .iter()
        .copied()
        .filter(|v| v.is_finite() && *v >= 0.0)
        .collect();
    if valid.len() < 2 || width <= 0.0 || height <= 0.0 {
        return None;
    }
    let max = valid.iter().copied().fold(0.0_f64, f64::max);
    if max <= 0.0 {
        return None;
    }
    let pad = 2.5;
    let span_y = (height - 2.0 * pad).max(1.0);
    let dx = width / (valid.len() - 1) as f64;
    let mut stroke = String::new();
    let mut area = format!("M 0.0,{height:.1}");
    for (i, v) in valid.iter().enumerate() {
        let x = i as f64 * dx;
        let y = (height - pad) - (v / max) * span_y;
        if i == 0 {
            stroke.push_str(&format!("M {x:.1},{y:.1}"));
        } else {
            stroke.push_str(&format!(" L {x:.1},{y:.1}"));
        }
        area.push_str(&format!(" L {x:.1},{y:.1}"));
    }
    area.push_str(&format!(" L {width:.1},{height:.1} Z"));
    Some((stroke, area))
}

#[component]
fn GlobalStatsBar(st: TransferState) -> Element {
    let app = use_context::<App>();
    let active_slots = st.active_slots();
    let slot_budget = st.slot_budget();
    let received = st.global_received();
    let total = st.global_total_bytes();
    let frac = total
        .filter(|t| *t > 0)
        .map(|t| received as f64 / t as f64)
        .unwrap_or(0.0);
    let per_slot = if active_slots > 0 {
        st.global_speed / active_slots as f64
    } else {
        0.0
    };
    let eta = st
        .global_eta_secs
        .map(fmt::eta)
        .unwrap_or_else(|| "—".to_string());
    let files_val = match st.global_file_totals() {
        Some((done, total_files)) => format!("{done}/{total_files}"),
        None => format!("{} done", st.global_done_files()),
    };
    let bytes_val = match total {
        Some(t) => format!("{} / {}", fmt::bytes(received), fmt::bytes(t)),
        None => fmt::bytes(received),
    };
    let speed_cls = if st.global_speed > 0.0 {
        "gstat-val accent"
    } else {
        "gstat-val"
    };
    let runs_n = st.ops.len();
    let slots_val = format!("{active_slots}/{slot_budget}");
    let spark = sparkline_paths(&st.global_speed_history, 128.0, 28.0);

    rsx! {
        div { class: "global-stats",
            div { class: "global-stats-top",
                div { class: "global-stats-metrics",
                    div { class: "gstat",
                        span { class: "gstat-label", "Speed" }
                        span { class: "{speed_cls}", "{fmt::rate(st.global_speed)}" }
                    }
                    div { class: "gstat",
                        span { class: "gstat-label", "Avg" }
                        span { class: "gstat-val", "{fmt::rate(st.global_avg_speed)}" }
                    }
                    div { class: "gstat",
                        span { class: "gstat-label", "Per slot" }
                        span { class: "gstat-val", "{fmt::rate(per_slot)}" }
                    }
                    div { class: "gstat",
                        span { class: "gstat-label", "Slots" }
                        span { class: "gstat-val", "{slots_val}" }
                    }
                    if runs_n > 1 {
                        div { class: "gstat",
                            span { class: "gstat-label", "Runs" }
                            span { class: "gstat-val", "{runs_n}" }
                        }
                    }
                    div { class: "gstat",
                        span { class: "gstat-label", "Files" }
                        span { class: "gstat-val", "{files_val}" }
                    }
                    div { class: "gstat",
                        span { class: "gstat-label", "Data" }
                        span { class: "gstat-val", "{bytes_val}" }
                    }
                    div { class: "gstat",
                        span { class: "gstat-label", "ETA" }
                        span { class: "gstat-val", "{eta}" }
                    }
                }
                div { class: "gstat-spark-wrap",
                    svg {
                        class: "gstat-spark",
                        width: "128",
                        height: "28",
                        view_box: "0 0 128 28",
                        fill: "none",
                        if let Some((stroke_d, area_d)) = spark {
                            path { d: "{area_d}", fill: "rgba(247, 179, 43, 0.16)" }
                            path {
                                d: "{stroke_d}",
                                stroke: "#f7b32b",
                                stroke_width: "1.6",
                                stroke_linecap: "round",
                                stroke_linejoin: "round",
                            }
                        } else {
                            path {
                                d: "M 0,25 L 128,25",
                                stroke: "rgba(92, 101, 117, 0.35)",
                                stroke_width: "1",
                            }
                        }
                    }
                }
                if runs_n > 1 {
                    Btn {
                        small: true,
                        kind: BtnKind::Ghost,
                        icon: Some("x"),
                        onclick: move |_| app.cancel_all(),
                        "Cancel all"
                    }
                }
            }
            if let Some(t) = total && t > 0 {
                div { class: "global-stats-bar", Bar { frac, thin: true } }
            }
        }
    }
}

const MAX_VISIBLE_DONE_ROWS: usize = 200;

#[component]
fn OpCard(op: OpRun) -> Element {
    let app = use_context::<App>();
    let mut show_done = use_signal(|| false);
    let mut collapsed = use_signal(|| false);
    let op_id = op.id;
    let app_done_thumbs = app.clone();
    use_effect(move || {
        if !show_done() {
            return;
        }
        let paths: Vec<String> = {
            let st = app_done_thumbs.transfers.read();
            st.ops
                .iter()
                .find(|o| o.id == op_id)
                .filter(|o| !matches!(o.kind, OpKind::Push))
                .map(|o| {
                    o.rows
                        .iter()
                        .rev()
                        .filter(|r| matches!(r.status, RowStatus::Done))
                        .take(MAX_VISIBLE_DONE_ROWS)
                        .map(|r| r.path.clone())
                        .collect()
                })
                .unwrap_or_default()
        };
        thumbs::enqueue_local_thumbs(&app_done_thumbs, paths);
    });
    // Hoisted out of the rsx: a computed prop inside a keyed for-loop is the alpha's
    // miscompilation shape; a plain local is safe.
    let local_rows = !matches!(op.kind, OpKind::Push);
    let total = op.total_bytes();
    let received = op.received();
    let frac = total
        .filter(|t| *t > 0)
        .map(|t| received as f64 / t as f64)
        .unwrap_or(0.0);
    let files = op.file_totals();
    let speed = op.speed();
    let eta = op.eta_secs.map(fmt::eta).unwrap_or_else(|| "—".to_string());
    let known_total = !op.folder || op.walk_done || op.planned.is_some();
    let kind_badge = match op.kind {
        OpKind::Pull => "sky",
        OpKind::Push => "amber",
        OpKind::SharePull => "teal",
    };

    let active_count = op.active_rows();
    let mut active_map: HashMap<u64, TransferRow> = HashMap::new();
    let mut other_rows: Vec<TransferRow> = Vec::new();
    let mut done_rows: Vec<TransferRow> = Vec::new();
    let mut done_bytes: u64 = 0;
    for row in op.rows.iter().cloned() {
        match row.status {
            RowStatus::Active => {
                active_map.insert(row.id, row);
            }
            RowStatus::Done => {
                done_bytes += row.received;
                done_rows.push(row);
            }
            RowStatus::Failed(_) | RowStatus::Cancelled => {
                other_rows.push(row);
            }
        }
    }
    let done_count = done_rows.len();
    let last_done = done_rows.last().map(|r| {
        let name = match &op.destination {
            Some(d) => fmt::rel(&r.path, d),
            None => r.path.clone(),
        };
        fmt::middle(&name, 42)
    });
    let done_chevron = if show_done() {
        "chevron-down"
    } else {
        "chevron-right"
    };
    let collapse_chevron = if collapsed() {
        "chevron-right"
    } else {
        "chevron-down"
    };
    let files_str = match files {
        Some((done, total_files)) => format!("{done}/{total_files} files"),
        None if done_count > 0 => format!("{done_count} done · {active_count} active"),
        None => format!("{} file(s) so far", op.rows.len()),
    };
    let bytes_str = match total {
        Some(t) => format!("{} / {}", fmt::bytes(received), fmt::bytes(t)),
        None => fmt::bytes(received),
    };
    let head_nums = if active_count > 0 && files.is_some() {
        format!("{active_count} active · {files_str} · {bytes_str}")
    } else {
        format!("{files_str} · {bytes_str}")
    };
    let rates_str = format!(
        "{} · avg {} · ETA {eta}",
        fmt::rate(speed),
        fmt::rate(op.avg_speed)
    );
    let slots = op.slots.clone();
    let all_settled = files.is_some_and(|(d, t)| d >= t);
    let bar_frac = if known_total && total.is_some() {
        frac
    } else {
        0.0
    };
    let multi_file =
        op.folder || files.is_some_and(|(_, t)| t > 1) || op.rows.len() > 1 || slots.len() > 1;
    let rows_cls = if multi_file {
        "op-rows fixed"
    } else {
        "op-rows"
    };
    let done_disabled = done_count == 0;
    let done_label = if done_count > 0 {
        format!("{done_count} finished ({})", fmt::bytes(done_bytes))
    } else {
        "0 finished".to_string()
    };
    let hidden_done = done_count.saturating_sub(MAX_VISIBLE_DONE_ROWS);
    let preview_items: Vec<(String, String)> = {
        let map = app.thumbs.read();
        op.preview_paths
            .iter()
            .filter_map(|p| {
                map.get(&thumbs::local_key(p))
                    .filter(|s| !s.is_empty())
                    .map(|uri| (p.clone(), uri.clone()))
            })
            .collect()
    };

    rsx! {
        div { class: "op-card",
            div { class: "op-head",
                div { class: "op-head-top",
                    IconBtn {
                        icon: collapse_chevron,
                        size: 14,
                        onclick: move |_| collapsed.toggle(),
                    }
                    span { class: "badge {kind_badge}", "{op.kind.word()}" }
                    div { class: "op-title", style: "flex: 1", "{op.label}" }
                    span { class: "op-head-nums", "{head_nums}" }
                    if let Some(dest) = &op.destination {
                        if !matches!(op.kind, OpKind::Push) {
                            {
                                let app = app.clone();
                                let dest = dest.clone();
                                rsx! {
                                    IconBtn {
                                        icon: "open-folder",
                                        size: 14,
                                        onclick: move |_| opsx::open(&app, std::path::Path::new(&dest)),
                                    }
                                }
                            }
                        }
                    }
                    {
                        let id = op.id;
                        let app_cancel = app.clone();
                        rsx! {
                            Btn {
                                small: true,
                                kind: BtnKind::Ghost,
                                icon: Some("x"),
                                onclick: move |_| app_cancel.cancel(id),
                                "Cancel"
                            }
                        }
                    }
                }
                div { class: "op-head-sub",
                    if let Some(dest) = &op.destination {
                        div { class: "op-sub", "→ {dest}" }
                    } else {
                        div { class: "op-sub" }
                    }
                    div { class: "op-head-rates", "{rates_str}" }
                }
            }
            div { class: "op-bar", Bar { frac: bar_frac, thin: true } }
            if !collapsed() {
                for note in op.notes.clone() {
                    div { class: "op-note", Icon { name: "info", size: 14 } span { "{note}" } }
                }
                div { class: "{rows_cls}",
                    if !slots.is_empty() {
                        div { class: "trow-grid",
                            for (slot_idx, slot_entry) in slots.into_iter().enumerate() {
                                if let SlotEntry::Active { row_id } = &slot_entry {
                                    if let Some(row) = active_map.get(row_id).cloned() {
                                        SlotTile { key: "slot-{slot_idx}", row, dest: op.destination.clone() }
                                    }
                                } else if let SlotEntry::Cooling { path, bytes, .. } = slot_entry {
                                    CoolingTile { key: "slot-{slot_idx}", path, bytes, dest: op.destination.clone() }
                                }
                            }
                        }
                    } else if op.failures.is_empty() {
                        div { class: "trow",
                            div { class: "trow-head",
                                if op.rows.is_empty() {
                                    span { style: "color: var(--accent); display: flex", Spinner { size: 13 } }
                                    span { class: "trow-path", style: "color: var(--muted)", "Preparing transfer…" }
                                } else if !all_settled {
                                    span { style: "color: var(--muted); display: flex", Icon { name: "clock", size: 13 } }
                                    span { class: "trow-path", style: "color: var(--muted)", "Queued — waiting for a free transfer slot" }
                                } else {
                                    span { style: "color: var(--teal); display: flex", Icon { name: "check", size: 13 } }
                                    span { class: "trow-path", style: "color: var(--muted)", "Finishing up…" }
                                }
                            }
                        }
                    }
                    for row in other_rows {
                        TRow { key: "{row.id}", row, dest: op.destination.clone(), local: local_rows }
                    }
                    for (path, reason) in op.failures.clone() {
                        div { class: "trow", key: "{path}",
                            div { class: "trow-head",
                                span { style: "color: var(--coral); display: flex", Icon { name: "alert", size: 14 } }
                                span { class: "trow-path", "{path}" }
                            }
                            div { class: "trow-reason", "{reason}" }
                        }
                    }
                }
                if !preview_items.is_empty() {
                    div { class: "op-strip",
                        for (path, uri) in preview_items {
                            StripThumb { key: "{path}", path, uri, cls: "op-strip-item" }
                        }
                    }
                }
                div { class: "op-foot",
                    Btn {
                        kind: BtnKind::Ghost,
                        small: true,
                        icon: Some(done_chevron),
                        disabled: done_disabled,
                        onclick: move |_| show_done.toggle(),
                        "{done_label}"
                    }
                    if let Some(last) = last_done {
                        span { class: "op-last-done", "✓ {last}" }
                    }
                }
                if done_count > 0 && show_done() {
                    div { class: "op-done-list",
                        for row in done_rows.into_iter().rev().take(MAX_VISIBLE_DONE_ROWS) {
                            TRow { key: "{row.id}", row, dest: op.destination.clone(), local: local_rows }
                        }
                        if hidden_done > 0 {
                            div { class: "op-done-cap", "Showing latest {MAX_VISIBLE_DONE_ROWS} of {done_count} finished files" }
                        }
                    }
                }
            }
        }
    }
}

#[component]
fn SlotTile(row: TransferRow, dest: Option<String>) -> Element {
    let name = match &dest {
        Some(d) => fmt::rel(&row.path, d),
        None => row.path.clone(),
    };
    let frac = row
        .size
        .filter(|s| *s > 0)
        .map(|s| row.received as f64 / s as f64)
        .unwrap_or(0.0);
    let nums = match row.size {
        Some(s) => format!("{} / {}", fmt::bytes(row.received), fmt::bytes(s)),
        None => fmt::bytes(row.received),
    };
    let eta = match row.eta_secs {
        Some(s) => fmt::eta(s),
        None => "—".to_string(),
    };
    let rate_str = if row.speed > 0.0 {
        format!("{} · {eta}", fmt::rate(row.speed))
    } else {
        "—".to_string()
    };

    rsx! {
        div { class: "trow-slot",
            div { class: "trow-head",
                span { style: "color: var(--accent); display: flex", Spinner { size: 13 } }
                span { class: "trow-path", "{fmt::middle(&name, 28)}" }
                span { class: "trow-rate", "{rate_str}" }
                span { class: "trow-nums", "{nums}" }
            }
            Bar { frac, state: "", thin: true }
        }
    }
}

#[component]
fn CoolingTile(path: String, bytes: u64, dest: Option<String>) -> Element {
    let name = match &dest {
        Some(d) => fmt::rel(&path, d),
        None => path,
    };

    rsx! {
        div { class: "trow-slot cooling",
            div { class: "trow-head",
                span { style: "color: var(--teal); display: flex", Icon { name: "check", size: 13 } }
                span { class: "trow-path", "{fmt::middle(&name, 34)}" }
                span { class: "trow-nums", "{fmt::bytes(bytes)}" }
            }
            Bar { frac: 1.0, state: "done", thin: true }
        }
    }
}

#[component]
fn TRow(row: TransferRow, dest: Option<String>, local: bool) -> Element {
    let app = use_context::<App>();
    let name = match &dest {
        Some(d) => fmt::rel(&row.path, d),
        None => row.path.clone(),
    };
    let frac = row
        .size
        .filter(|s| *s > 0)
        .map(|s| row.received as f64 / s as f64)
        .unwrap_or(0.0);
    let (bar_state, status_icon) = match &row.status {
        RowStatus::Active => ("", "spinner"),
        RowStatus::Done => ("done", "check"),
        RowStatus::Failed(_) => ("failed", "alert"),
        // Neutral bar, not the failed one: the bytes are kept, and the position is the truth.
        RowStatus::Cancelled => ("", "x"),
    };
    let status_color = match &row.status {
        RowStatus::Done => "var(--teal)",
        RowStatus::Failed(_) => "var(--coral)",
        _ => "var(--muted)",
    };
    let nums = match row.size {
        Some(s) => format!("{} / {}", fmt::bytes(row.received), fmt::bytes(s)),
        None => fmt::bytes(row.received),
    };
    let eta = match (&row.status, row.eta_secs) {
        (RowStatus::Active, Some(s)) => fmt::eta(s),
        _ => "—".to_string(),
    };
    let active_rate = if row.resumed_from > 0 {
        format!("{} · ETA {eta} · resumed", fmt::rate(row.speed))
    } else {
        format!("{} · ETA {eta}", fmt::rate(row.speed))
    };
    let thumb_uri = if local && matches!(row.status, RowStatus::Done) {
        app.thumbs
            .read()
            .get(&thumbs::local_key(&row.path))
            .filter(|s| !s.is_empty())
            .cloned()
    } else {
        None
    };
    let trow_cls = if thumb_uri.is_some() {
        "trow has-thumb"
    } else {
        "trow"
    };

    rsx! {
        div { class: "{trow_cls}",
            if let Some(uri) = thumb_uri {
                {
                    let app_open_file = app.clone();
                    let file_path = row.path.clone();
                    rsx! {
                        img {
                            class: "trow-thumb",
                            src: "{uri}",
                            alt: "",
                            onclick: move |_| opsx::open(&app_open_file, std::path::Path::new(&file_path)),
                        }
                    }
                }
            }
            div { class: "trow-body",
                div { class: "trow-head",
                    if matches!(row.status, RowStatus::Active) {
                        span { style: "color: var(--accent); display: flex", Spinner { size: 13 } }
                    } else {
                        span {
                            style: "color: {status_color}; display: flex",
                            Icon { name: status_icon, size: 14 }
                        }
                    }
                    span { class: "trow-path", "{fmt::middle(&name, 58)}" }
                    if matches!(row.status, RowStatus::Active) {
                        span { class: "trow-rate", "{active_rate}" }
                    }
                    span { class: "trow-nums", "{nums}" }
                    if local && matches!(row.status, RowStatus::Done) {
                        {
                            let app = app.clone();
                            let path = row.path.clone();
                            rsx! {
                                IconBtn {
                                    icon: "open-folder",
                                    size: 14,
                                    onclick: move |_| {
                                        let p = std::path::Path::new(&path);
                                        opsx::open(&app, p.parent().unwrap_or(p));
                                    },
                                }
                            }
                        }
                    }
                }
                Bar { frac, state: bar_state, thin: true }
                if let Some(note) = &row.note {
                    div { class: "trow-note", "{note}" }
                }
                if let RowStatus::Failed(reason) = &row.status {
                    div { class: "trow-reason", "{reason}" }
                }
            }
        }
    }
}

#[component]
fn HistDoneRow(path: String, bytes: u64, dest: Option<String>) -> Element {
    let app = use_context::<App>();
    let name = match &dest {
        Some(d) => fmt::rel(&path, d),
        None => path.clone(),
    };
    let thumb_uri = app
        .thumbs
        .read()
        .get(&thumbs::local_key(&path))
        .filter(|s| !s.is_empty())
        .cloned();
    let app_img = app.clone();
    let img_path = path.clone();
    let app_dir = app.clone();
    let dir_path = path;

    rsx! {
        div { class: "hist-done-row",
            if let Some(uri) = thumb_uri {
                img {
                    class: "trow-thumb",
                    src: "{uri}",
                    alt: "",
                    onclick: move |_| opsx::open(&app_img, std::path::Path::new(&img_path)),
                }
            } else {
                span {
                    style: "color: var(--teal); display: flex; flex-shrink: 0",
                    Icon { name: "check", size: 14 }
                }
            }
            span { class: "trow-path", "{fmt::middle(&name, 56)}" }
            span { class: "trow-nums", "{fmt::bytes(bytes)}" }
            IconBtn {
                icon: "open-folder",
                size: 14,
                onclick: move |_| {
                    let p = std::path::Path::new(&dir_path);
                    opsx::open(&app_dir, p.parent().unwrap_or(p));
                },
            }
        }
    }
}

#[component]
fn StripThumb(path: String, uri: String, cls: &'static str) -> Element {
    let app = use_context::<App>();
    rsx! {
        div {
            class: "{cls}",
            onclick: move |_| opsx::open(&app, std::path::Path::new(&path)),
            img { class: "hist-strip-img", src: "{uri}", alt: "" }
        }
    }
}

#[component]
fn HistRow(summary: RunSummary) -> Element {
    let mut app = use_context::<App>();
    let mut open = use_signal(|| false);
    let at = summary
        .at
        .duration_since(UNIX_EPOCH)
        .map(|d| fmt::date(d.as_secs()))
        .unwrap_or_default();
    let id = summary.id;
    let app_hist_done = app.clone();
    use_effect(move || {
        if !open() {
            return;
        }
        let paths: Vec<String> = {
            let st = app_hist_done.transfers.read();
            st.history
                .iter()
                .find(|s| s.id == id)
                .map(|s| {
                    s.done_files
                        .iter()
                        .rev()
                        .take(MAX_VISIBLE_DONE_ROWS)
                        .map(|(p, _)| p.clone())
                        .collect()
                })
                .unwrap_or_default()
        };
        thumbs::enqueue_local_thumbs(&app_hist_done, paths);
    });

    let thumb_items: Vec<(String, String)> = {
        let map = app.thumbs.read();
        summary
            .thumb_paths
            .iter()
            .filter_map(|p| {
                map.get(&thumbs::local_key(p))
                    .filter(|s| !s.is_empty())
                    .map(|uri| (p.clone(), uri.clone()))
            })
            .take(crate::state::MAX_HISTORY_THUMBS)
            .collect()
    };
    let has_failures = !summary.failures.is_empty();
    let has_done_files = !summary.done_files.is_empty();
    let can_expand = has_failures || has_done_files;
    let status_icon = if summary.ok { "check" } else { "alert" };
    let status_color = if summary.ok {
        "var(--teal)"
    } else {
        "var(--coral)"
    };
    let open_chevron = if open() {
        "chevron-down"
    } else {
        "chevron-right"
    };
    let toggle_label = if open() {
        "Hide"
    } else if has_failures {
        "Details"
    } else {
        "Files"
    };
    let extra_files = summary.files.saturating_sub(thumb_items.len());
    let hidden_done = summary.files.saturating_sub(summary.done_files.len());

    rsx! {
        div { class: "hist-row",
            div { class: "hist-head",
                span {
                    style: "color: {status_color}; display: flex; flex-shrink: 0",
                    Icon { name: status_icon, size: 17 }
                }
                div { style: "min-width: 0; flex: 1",
                    div { class: "hist-title", "{summary.title}" }
                    div { class: "hist-sub",
                        "{summary.files} file(s) · {fmt::bytes(summary.bytes)} {summary.detail} · {at}"
                    }
                }
                div { class: "hist-actions",
                    if let Some(dest) = &summary.local_dest {
                        {
                            let app = app.clone();
                            let dest = dest.clone();
                            rsx! {
                                IconBtn {
                                    icon: "open-folder",
                                    onclick: move |_| opsx::open(&app, std::path::Path::new(&dest)),
                                }
                            }
                        }
                    }
                    if has_failures {
                        span { class: "badge coral", "{summary.failures.len()} failed" }
                        if let Some(retry_spec) = summary.retry.clone() {
                            {
                                let app_retry = app.clone();
                                rsx! {
                                    Btn {
                                        small: true,
                                        icon: Some("refresh"),
                                        onclick: move |_| opsx::retry_run(&app_retry, retry_spec.clone()),
                                        "Retry"
                                    }
                                }
                            }
                        }
                    }
                    if can_expand {
                        Btn {
                            small: true,
                            kind: BtnKind::Ghost,
                            icon: Some(open_chevron),
                            onclick: move |_| open.toggle(),
                            "{toggle_label}"
                        }
                    }
                    IconBtn {
                        icon: "x",
                        onclick: move |_| app.transfers.write().history.retain(|s| s.id != id),
                    }
                }
            }
            if !thumb_items.is_empty() {
                div { class: "hist-strip",
                    for (path, uri) in thumb_items {
                        StripThumb { key: "{path}", path, uri, cls: "hist-strip-item" }
                    }
                    if extra_files > 0 && can_expand {
                        button {
                            class: "hist-strip-more",
                            onclick: move |_| open.toggle(),
                            "+{extra_files}"
                        }
                    }
                }
            }
            if open() && has_failures {
                div { class: "fail-list",
                    for (path, reason) in summary.failures.clone() {
                        div { class: "fail-item", key: "{path}", "{path} — {reason}" }
                    }
                }
            }
            if open() && has_done_files {
                div { class: "hist-done-list",
                    for (path, bytes) in summary.done_files.iter().rev().take(MAX_VISIBLE_DONE_ROWS).cloned() {
                        HistDoneRow { key: "{path}", path, bytes, dest: summary.local_dest.clone() }
                    }
                    if hidden_done > 0 {
                        div { class: "op-done-cap", "Showing latest {MAX_VISIBLE_DONE_ROWS} of {summary.files} finished files" }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sparkline_paths_rejects_empty_zero_and_builds_bounded_svg_paths() {
        assert_eq!(sparkline_paths(&VecDeque::new(), 128.0, 28.0), None);
        assert_eq!(sparkline_paths(&VecDeque::from([100.0]), 128.0, 28.0), None);
        assert_eq!(
            sparkline_paths(&VecDeque::from([0.0, 0.0, 0.0]), 128.0, 28.0),
            None
        );

        let samples = VecDeque::from([0.0, 50.0, 100.0]);
        let (stroke, area) = sparkline_paths(&samples, 128.0, 28.0).expect("paths");
        assert!(stroke.starts_with("M 0.0,25.5 "), "got {stroke}");
        assert!(stroke.contains("L 128.0,2.5"), "got {stroke}");
        assert!(area.ends_with(" L 128.0,28.0 Z"), "got {area}");
        assert!(!stroke.contains("NaN") && !area.contains("NaN"));
    }
}
