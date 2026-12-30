//! Operation orchestration: each helper binds arguments, calls one ops method, and renders
//! the outcome. No decision about the service is made here — guards, routes, retries and
//! verification all belong to core, exactly as they do for the CLI.

use std::path::PathBuf;
use std::time::SystemTime;

use dioxus_native::prelude::dioxus_vdom::spawn_forever;
use dioxus_native::prelude::*;
use terabox_core::CancellationToken;
use terabox_core::ops::{Fetch, Put};

use crate::fmt;
use crate::state::{App, OpKind, RetrySpec, RunSummary, ToastKind};

/// Where a pull lands unless the user says otherwise.
pub fn default_download_dir() -> PathBuf {
    dirs::download_dir()
        .or_else(dirs::home_dir)
        .unwrap_or_else(|| PathBuf::from("."))
}

/// Default pull destination for the active account: the UI preference override when set,
/// otherwise the account's configured `target_dir`, otherwise [`default_download_dir`].
pub fn default_download_dir_for(app: &App) -> PathBuf {
    if let Some(dir) = app.prefs.peek().download_dir.as_deref() {
        let trimmed = dir.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    app.ops()
        .and_then(|o| o.default_target_dir(None))
        .unwrap_or_else(default_download_dir)
}

/// The native file picker, off the UI thread. `rfd` talks to the desktop portal on Linux —
/// the same backend the renderer's own file input uses.
pub async fn pick_files() -> Vec<PathBuf> {
    rfd::AsyncFileDialog::new()
        .pick_files()
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|h| h.path().to_path_buf())
        .collect()
}

pub async fn pick_folder() -> Option<PathBuf> {
    rfd::AsyncFileDialog::new()
        .pick_folder()
        .await
        .map(|h| h.path().to_path_buf())
}

pub fn copy(text: &str) -> bool {
    match arboard::Clipboard::new() {
        Ok(mut cb) => cb.set_text(text.to_string()).is_ok(),
        Err(_) => false,
    }
}

/// Open a local path with the desktop's default handler — fire-and-forget, the way a file
/// manager does. Linux-only (`xdg-open`), matching the platform the window ships for; a failure
/// is a toast, never a blocked UI. Drive paths are not local paths: callers open pull targets
/// and destination folders only.
pub fn open(app: &App, path: &std::path::Path) {
    match std::process::Command::new("xdg-open").arg(path).spawn() {
        Ok(mut child) => {
            std::thread::spawn(move || {
                let _ = child.wait();
            });
        }
        Err(e) => {
            app.toast(
                ToastKind::Error,
                "Couldn't open",
                Some(format!("{}: {e}", path.display())),
            );
        }
    }
}

/// Open an external `http(s)` URL in the system default browser, fire-and-forget.
pub fn open_url(app: &App, url: &str) {
    #[cfg(target_os = "macos")]
    let mut cmd = {
        let mut c = std::process::Command::new("open");
        c.arg(url);
        c
    };
    #[cfg(target_os = "windows")]
    let mut cmd = {
        let mut c = std::process::Command::new("cmd");
        c.args(["/C", "start", "", url]);
        c
    };
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    let mut cmd = {
        let mut c = std::process::Command::new("xdg-open");
        c.arg(url);
        c
    };

    match cmd.spawn() {
        Ok(mut child) => {
            std::thread::spawn(move || {
                let _ = child.wait();
            });
        }
        Err(e) => {
            app.toast(
                ToastKind::Error,
                "Couldn't open link",
                Some(format!("{url}: {e}")),
            );
        }
    }
}

fn summary(
    id: u64,
    title: String,
    ok: bool,
    files: usize,
    bytes: u64,
    failures: Vec<(String, String)>,
    detail: String,
) -> RunSummary {
    RunSummary {
        id,
        title,
        ok,
        files,
        bytes,
        failures,
        at: SystemTime::now(),
        detail,
        // Only a pull knows a local folder worth opening; its arms set this.
        local_dest: None,
        thumb_paths: Vec::new(),
        done_files: Vec::new(),
        retry: None,
    }
}

/// A pull: a drive path (file or folder) or a whole share link, into `to`, with core's default
/// knobs. The thin wrapper the selection bar and Resume use; the Download modal builds its own
/// `Fetch` and calls [`download_fetch`] so its advanced knobs reach core untouched.
pub fn download(
    app: &App,
    source: String,
    is_dir: bool,
    is_share: bool,
    to: PathBuf,
    force: bool,
    allow_root: bool,
) {
    download_fetch(
        app,
        source,
        is_share,
        Fetch {
            to: Some(to),
            force,
            recursive: is_dir,
            allow_root,
            concurrency: app.default_concurrency(),
            spans: app.default_spans(),
            ..Default::default()
        },
    );
}

/// A pull with the caller's own `Fetch`: the modal's advanced knobs (concurrency, spans, share
/// staging) ride it straight to core, which owns every decision about what they mean — including
/// recursion, which rides in `fetch.recursive` rather than a separate flag.
pub fn download_fetch(app: &App, source: String, is_share: bool, fetch: Fetch) {
    let Some(ops) = app.ops() else { return };
    let kind = if is_share {
        OpKind::SharePull
    } else {
        OpKind::Pull
    };
    let label = if is_share {
        format!("share {}", fmt::middle(&source, 48))
    } else {
        format!("get {source}")
    };
    let (op, reporter) = app.start_op(
        label.clone(),
        kind,
        fetch.concurrency.max(1),
        fetch.recursive,
    );
    // Registered before the spawn: the card is on screen the moment start_op returns, and a
    // Cancel click in that first instant must already find the token.
    let cancel = CancellationToken::new();
    app.cancel_tokens
        .lock()
        .expect("cancel tokens")
        .insert(op, cancel.clone());
    // The card and toasts name the destination folder. Both callers set `to`; the fallback only
    // guards the display line — a `None` destination stays core's to resolve through the profile.
    let to = fetch
        .to
        .clone()
        .unwrap_or_else(|| default_download_dir_for(app));
    let retry_spec = RetrySpec::Pull {
        source: source.clone(),
        is_share,
        recursive: fetch.recursive,
        to: to.clone(),
        force: fetch.force,
        allow_root: fetch.allow_root,
        concurrency: fetch.concurrency,
        spans: fetch.spans,
        keep_copy: fetch.keep_copy,
        save_to: fetch.save_to.clone(),
    };
    let mut app = app.clone();
    // Root scope: the click that starts this closes the modal (or switches the view) that
    // handled it, and a scope-tied `spawn` would cancel the run before its first poll.
    spawn_forever(async move {
        // For drive folders without blocking pre-count, count the tree in parallel via
        // `api/list` so total files, total bytes, progress bar, and ETA appear as soon as
        // the listing finishes — without delaying the first downloaded byte.
        let count_task = if !is_share && fetch.recursive && !fetch.pre_count {
            let ops = ops.clone();
            let src = source.clone();
            let reporter = reporter.clone();
            let cancel = cancel.clone();
            Some(tokio::spawn(async move {
                if let Ok(count) = ops.count_folder(None, &src, &cancel).await
                    && count.failures.is_empty()
                {
                    reporter(terabox_core::progress::Event::Planned {
                        files: count.files,
                        bytes: count.bytes,
                    });
                }
            }))
        } else {
            None
        };
        let result = if is_share {
            ops.get_share_with_password(None, &source, None, &fetch, &reporter, &cancel)
                .await
        } else {
            ops.get_with_progress(None, &source, &fetch, &reporter, &cancel)
                .await
        };
        if let Some(task) = count_task {
            task.abort();
        }
        match result {
            Ok(report) => {
                let bytes: u64 = report.files.iter().map(|f| f.bytes).sum();
                let ok = report.complete();
                let failures = report
                    .failures
                    .iter()
                    .map(|f| (f.path.clone(), f.reason.clone()))
                    .collect();
                let n = report.files.len();
                let mut s = summary(
                    op,
                    label,
                    ok,
                    n,
                    bytes,
                    failures,
                    format!("→ {}", to.display()),
                );
                s.local_dest = Some(to.display().to_string());
                s.thumb_paths = report
                    .files
                    .iter()
                    .map(|f| f.target.display().to_string())
                    .filter(|p| crate::thumbs::is_local_image(p))
                    .take(crate::state::MAX_HISTORY_THUMBS)
                    .collect();
                let skip = report
                    .files
                    .len()
                    .saturating_sub(crate::state::MAX_HISTORY_FILES);
                s.done_files = report
                    .files
                    .iter()
                    .skip(skip)
                    .map(|f| (f.target.display().to_string(), f.bytes))
                    .collect();
                if !ok {
                    s.retry = Some(retry_spec);
                }
                app.finish_op(op, s);
                if ok {
                    app.ok(
                        "Download complete",
                        format!("{n} file(s) · {} → {}", fmt::bytes(bytes), to.display()),
                    );
                } else {
                    app.toast(
                        ToastKind::Error,
                        "Download finished with losses",
                        Some(format!(
                            "{} file(s) could not be fetched — named in Transfers",
                            report.failures.len()
                        )),
                    );
                }
                // The on-disk inventory changed: partials were sealed or created.
                *app.inv_epoch.write() += 1;
            }
            Err(e) => {
                let mut s = summary(
                    op,
                    label,
                    false,
                    0,
                    0,
                    vec![(source, e.to_string())],
                    String::new(),
                );
                // A stopped or failed pull still leaves its folder worth opening.
                s.local_dest = Some(to.display().to_string());
                s.retry = Some(retry_spec);
                app.finish_op(op, s);
                app.fail(&e);
                // A stopped or failed run leaves its partial in the inventory — show it.
                *app.inv_epoch.write() += 1;
            }
        }
    });
}

/// A push: local files (or one folder tree) into a drive folder.
pub fn upload(app: &App, sources: Vec<PathBuf>, to: String, force: bool) {
    let Some(ops) = app.ops() else { return };
    let label = if sources.len() == 1 {
        format!(
            "put {}",
            sources[0]
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_else(|| sources[0].display().to_string())
        )
    } else {
        format!("put {} items", sources.len())
    };
    let default_concurrency = app.default_concurrency();
    let is_multi = sources.len() > 1 || sources.iter().any(|p| p.is_dir());
    let (op, reporter) = app.start_op(label.clone(), OpKind::Push, default_concurrency, is_multi);
    let cancel = CancellationToken::new();
    app.cancel_tokens
        .lock()
        .expect("cancel tokens")
        .insert(op, cancel.clone());
    let retry_spec = RetrySpec::Push {
        sources: sources.clone(),
        to: to.clone(),
        force,
    };
    let mut app = app.clone();
    // Root scope, as for a pull: the upload modal is gone the moment this is started.
    spawn_forever(async move {
        let put = Put {
            to: Some(to.clone()),
            force,
            recursive: true,
            concurrency: default_concurrency,
        };
        match ops
            .put_with_progress(None, &sources, &put, &reporter, &cancel)
            .await
        {
            Ok(report) => {
                let bytes: u64 = report.files.iter().map(|f| f.bytes).sum();
                let ok = report.complete();
                let failures = report
                    .failures
                    .iter()
                    .map(|f| (f.path.clone(), f.reason.clone()))
                    .collect();
                let n = report.files.len();
                let mut s = summary(op, label, ok, n, bytes, failures, format!("→ {to}"));
                s.thumb_paths = sources
                    .iter()
                    .filter(|p| p.is_file())
                    .map(|p| p.display().to_string())
                    .filter(|p| crate::thumbs::is_local_image(p))
                    .take(crate::state::MAX_HISTORY_THUMBS)
                    .collect();
                if !ok {
                    s.retry = Some(retry_spec);
                }
                app.finish_op(op, s);
                if ok {
                    app.ok(
                        "Upload complete",
                        format!("{n} file(s) · {} → {to}", fmt::bytes(bytes)),
                    );
                } else {
                    app.toast(
                        ToastKind::Error,
                        "Upload finished with losses",
                        Some(format!(
                            "{} item(s) could not be sent — named in Transfers",
                            report.failures.len()
                        )),
                    );
                }
                app.bump_drive();
                *app.inv_epoch.write() += 1;
            }
            Err(e) => {
                let mut s = summary(
                    op,
                    label,
                    false,
                    0,
                    0,
                    vec![(to, e.to_string())],
                    String::new(),
                );
                s.retry = Some(retry_spec);
                app.finish_op(op, s);
                app.fail(&e);
                *app.inv_epoch.write() += 1;
            }
        }
    });
}

/// Re-run a failed or partial transfer from history, keeping resume behaviour (`force: false` on
/// pulls so already-complete files are skipped cleanly).
pub fn retry_run(app: &App, spec: RetrySpec) {
    match spec {
        RetrySpec::Pull {
            source,
            is_share,
            recursive,
            to,
            force: _,
            allow_root,
            concurrency,
            spans,
            keep_copy,
            save_to,
        } => download_fetch(
            app,
            source,
            is_share,
            Fetch {
                to: Some(to),
                force: false,
                recursive,
                allow_root,
                concurrency,
                spans,
                keep_copy,
                save_to,
                ..Default::default()
            },
        ),
        RetrySpec::Invoker {
            browser_id,
            seq,
            to,
            concurrency,
            spans,
        } => download_invoker_fetch(
            app,
            browser_id,
            seq,
            Fetch {
                to: Some(to),
                force: false,
                recursive: true,
                concurrency,
                spans,
                invoker_handover: app.prefs.peek().invoker_handover,
                ..Default::default()
            },
        ),
        RetrySpec::Push { sources, to, force } => upload(app, sources, to, force),
    }
}

/// Start a web-invoker transfer (`terabox://transfer/?browserid=…&seq=…`) into the default
/// download directory using the account's default concurrency and spans.
pub fn download_invoker(app: &App, browser_id: String, seq: String) {
    let to = default_download_dir_for(app);
    download_invoker_fetch(
        app,
        browser_id,
        seq,
        Fetch {
            to: Some(to),
            force: false,
            recursive: true,
            concurrency: app.default_concurrency(),
            spans: app.default_spans(),
            invoker_handover: app.prefs.peek().invoker_handover,
            ..Default::default()
        },
    );
}

pub fn download_invoker_fetch(app: &App, browser_id: String, seq: String, fetch: Fetch) {
    let Some(ops) = app.ops() else { return };
    let label = format!("transfer #{}", fmt::middle(&seq, 24));
    let (op, reporter) = app.start_op(
        label.clone(),
        OpKind::SharePull,
        fetch.concurrency.max(1),
        true,
    );
    let cancel = CancellationToken::new();
    app.cancel_tokens
        .lock()
        .expect("cancel tokens")
        .insert(op, cancel.clone());
    let to = fetch
        .to
        .clone()
        .unwrap_or_else(|| default_download_dir_for(app));
    let retry_spec = RetrySpec::Invoker {
        browser_id: browser_id.clone(),
        seq: seq.clone(),
        to: to.clone(),
        concurrency: fetch.concurrency,
        spans: fetch.spans,
    };
    let mut app = app.clone();
    spawn_forever(async move {
        let result = ops
            .get_invoker_with_progress(None, &browser_id, &seq, &fetch, &reporter, &cancel)
            .await;
        match result {
            Ok(report) => {
                let bytes: u64 = report.files.iter().map(|f| f.bytes).sum();
                let ok = report.complete();
                let failures = report
                    .failures
                    .iter()
                    .map(|f| (f.path.clone(), f.reason.clone()))
                    .collect();
                let n = report.files.len();
                let mut s = summary(
                    op,
                    label,
                    ok,
                    n,
                    bytes,
                    failures,
                    format!("→ {}", to.display()),
                );
                s.local_dest = Some(to.display().to_string());
                s.thumb_paths = report
                    .files
                    .iter()
                    .map(|f| f.target.display().to_string())
                    .filter(|p| crate::thumbs::is_local_image(p))
                    .take(crate::state::MAX_HISTORY_THUMBS)
                    .collect();
                let skip = report
                    .files
                    .len()
                    .saturating_sub(crate::state::MAX_HISTORY_FILES);
                s.done_files = report
                    .files
                    .iter()
                    .skip(skip)
                    .map(|f| (f.target.display().to_string(), f.bytes))
                    .collect();
                if !ok {
                    s.retry = Some(retry_spec);
                }
                app.finish_op(op, s);
                if ok {
                    app.ok(
                        "Download complete",
                        format!("{n} file(s) · {} → {}", fmt::bytes(bytes), to.display()),
                    );
                } else {
                    app.toast(
                        ToastKind::Error,
                        "Download finished with losses",
                        Some(format!(
                            "{} file(s) could not be fetched — named in Transfers",
                            report.failures.len()
                        )),
                    );
                }
                *app.inv_epoch.write() += 1;
            }
            Err(e) => {
                let mut s = summary(
                    op,
                    label,
                    false,
                    0,
                    0,
                    vec![(format!("seq={seq}"), e.to_string())],
                    String::new(),
                );
                s.local_dest = Some(to.display().to_string());
                s.retry = Some(retry_spec);
                app.finish_op(op, s);
                app.fail(&e);
                *app.inv_epoch.write() += 1;
            }
        }
    });
}

/// Remove exactly the partials a plan already named.
pub fn prune(app: &App, keys: Vec<String>) {
    let Some(ops) = app.ops() else { return };
    match ops.transfers_prune(&keys) {
        Ok(()) => {
            app.ok("Cleaned up", format!("{} partial(s) removed", keys.len()));
            let mut epoch = app.inv_epoch;
            *epoch.write() += 1;
        }
        Err(e) => app.fail(&e),
    }
}
