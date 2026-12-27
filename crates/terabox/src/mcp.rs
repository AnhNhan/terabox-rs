//! The MCP face: `terabox mcp serve`. Presentation only — every tool binds one ops call and
//! serializes the same payload `terabox --json` prints, and a failure carries the same
//! `{kind, message, hint}` object. No decision about the service is made here: guards, routes,
//! retries, cache tiers and verification all belong to core, exactly as they do for the CLI.
//!
//! Two shapes of tool, because a transfer can outlive any client's request timeout:
//! - reads (`ls`, `search`, `link`) and drive writes (`del`, `mkdir`, `rename`, `mv`, `share`)
//!   block and return their result;
//! - `get`/`put` return a `job_id` at once and run in the background; the agent polls `job_status`
//!   for a progress snapshot and the final report, and `job_cancel` stops one (its partial stays
//!   resumable). The job registry is presentation state, mirroring the desktop window's
//!   `opsx.rs` — core's ops layer stays the only API.
//!
//! Sign-in is deliberately a CLI step: there is no login tool, so a password never enters an
//! agent's transcript. The auth tools manage profiles `terabox auth login` already registered;
//! an unauthenticated call answers `AuthRequired` with the hint to run that command.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{CallToolResult, ContentBlock, Implementation, ServerCapabilities, ServerConfig};
use rmcp::{
    ErrorData as McpError, ServerHandler, ServiceExt, schemars, tool, tool_handler, tool_router,
};
use serde_json::{Value, json};
use terabox_core::CancellationToken;
use terabox_core::config::Paths;
use terabox_core::error::TeraBoxError;
use terabox_core::ops::{Fetch, Ops, Put, SearchQuery, ShareCreate};
use terabox_core::progress::{Event, Reporter};

/// What the server tells a client at `initialize`: the auth model, the two tool shapes, and the
/// error vocabulary, so an agent knows how to drive it without reading the CLI manual.
const INSTRUCTIONS: &str = "TeraBox drive operations over MCP. Sign-in is a CLI step: run \
    `terabox auth login` first — these tools act on registered profiles and never take a password. \
    auth_status/auth_list/auth_switch/auth_logout manage them. Every tool takes \
    an optional `account` name (else TERABOX_ACCOUNT, else the active profile). Reads \
    (ls/search/link/du/dupes/trash_list/share_list) and drive writes \
    (del/mkdir/rename/mv/share/share_save/share_cancel/trash_restore/trash_delete/trash_clear) \
    return their result directly; del, trash_delete, trash_clear, and share_cancel require yes:true. \
    Transfers (get/put) return a job_id immediately (default concurrency is tier-aware: 4 free, \
    12 premium): poll job_status for progress and the final report, job_cancel to stop one \
    (partials stay resumable); pass dry_run:true to inspect the transfer plan directly without \
    moving bytes or mutating state. A failed tool returns {kind, message, hint} — the same error \
    object `terabox --json` emits. AuthRequired means run `terabox auth login`.";

/// Run the stdio server until either stdio closes (EOF) or an operator signal arrives.
/// - On client disconnect (stdio EOF): running jobs are left to finish on their own without
///   cancellation, and the process exits once they settle.
/// - On SIGINT/SIGTERM: running jobs are cancelled cooperatively so their partials survive, then
///   the process exits.
pub async fn serve(wire_dump: Option<&Path>) -> terabox_core::error::Result<()> {
    let paths = Paths::resolve()?;
    paths.create_all()?;
    let ops = Arc::new(Ops::new(paths, wire_dump).await?);
    let server = TeraboxMcp::new(ops);
    let running = server
        .clone()
        .serve(rmcp::transport::stdio())
        .await
        .map_err(|e| TeraBoxError::Internal(format!("mcp stdio transport: {e}")))?;
    tracing::info!("terabox mcp serve: listening on stdio");
    let transport_cancel = running.cancellation_token();
    tokio::select! {
        _ = wait_for_signal() => {
            tracing::info!("terabox mcp serve: signal received, cancelling running jobs");
            server.shutdown_jobs().await;
            transport_cancel.cancel();
        }
        _ = running.waiting() => {
            tracing::info!("terabox mcp serve: stdio closed, waiting for running jobs to finish");
            server.wait_for_jobs().await;
        }
    }
    Ok(())
}

/// SIGINT or SIGTERM, whichever first. The transport's lifetime is not the process's: this is the
/// only thing that ends `serve`, so a disconnected client leaves jobs running.
async fn wait_for_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        match signal(SignalKind::terminate()) {
            Ok(mut term) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {},
                    _ = term.recv() => {},
                }
            }
            // No SIGTERM handler available: Ctrl+C still ends it.
            Err(_) => {
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

/// The server: one ops layer shared by every tool, and the background transfer jobs it spawned.
#[derive(Clone)]
pub struct TeraboxMcp {
    ops: Arc<Ops>,
    jobs: Arc<Mutex<Jobs>>,
    tool_router: ToolRouter<Self>,
}

impl TeraboxMcp {
    pub fn new(ops: Arc<Ops>) -> Self {
        Self {
            ops,
            jobs: Arc::new(Mutex::new(Jobs::default())),
            tool_router: Self::tool_router(),
        }
    }

    /// The profile to act as: the tool's `account`, else `TERABOX_ACCOUNT`, else core's active
    /// profile. The environment belongs to the face (core never reads it), exactly as the CLI's
    /// `--account` flag carries it, so both faces resolve one account the same way.
    fn account(named: Option<String>) -> Option<String> {
        named.or_else(|| std::env::var("TERABOX_ACCOUNT").ok())
    }

    /// Cancel every running job and wait for it to settle, so a cooperative stop flushes its
    /// partial before the process exits. Lock order is always jobs → job, never the reverse.
    async fn shutdown_jobs(&self) {
        let handles: Vec<tokio::task::JoinHandle<()>> = {
            let jobs = self.jobs.lock().expect("jobs");
            jobs.entries
                .values()
                .flat_map(|job| {
                    job.cancel.cancel();
                    job.inner.lock().expect("job").handle.take()
                })
                .collect()
        };
        for handle in handles {
            let _ = handle.await;
        }
    }

    /// Wait for every running job to finish without cancelling it (used on stdio EOF).
    async fn wait_for_jobs(&self) {
        let handles: Vec<tokio::task::JoinHandle<()>> = {
            let jobs = self.jobs.lock().expect("jobs");
            jobs.entries
                .values()
                .flat_map(|job| job.inner.lock().expect("job").handle.take())
                .collect()
        };
        for handle in handles {
            let _ = handle.await;
        }
    }

    fn insert_job(&self, cancel: CancellationToken, inner: Arc<Mutex<JobInner>>) -> u64 {
        let mut jobs = self.jobs.lock().expect("jobs");
        let id = jobs.next_id;
        jobs.next_id += 1;
        jobs.entries.insert(id, Job { cancel, inner });
        jobs.prune_settled();
        id
    }

    /// Spawn a pull as a background job and return its id at once. A share link routes through
    /// `get_share_with_password`, a drive path through `get_with_progress` — the same split the
    /// CLI's `get` makes, with the same `Fetch`.
    fn spawn_get(
        &self,
        account: Option<String>,
        source: String,
        mut fetch: Fetch,
        password: Option<String>,
        concurrency: Option<usize>,
    ) -> u64 {
        let cancel = CancellationToken::new();
        let inner = Arc::new(Mutex::new(JobInner::new("get", source.clone())));
        let task_inner = inner.clone();
        let task_cancel = cancel.clone();
        let ops = self.ops.clone();
        let reporter = fold_reporter(inner.clone());
        let handle = tokio::spawn(async move {
            fetch.concurrency = match concurrency {
                Some(n) => n.max(1),
                None => ops.default_concurrency(account.as_deref()).await,
            };
            let result = if source.starts_with("http://") || source.starts_with("https://") {
                ops.get_share_with_password(
                    account.as_deref(),
                    &source,
                    password.as_deref(),
                    &fetch,
                    &reporter,
                    &task_cancel,
                )
                .await
            } else {
                ops.get_with_progress(account.as_deref(), &source, &fetch, &reporter, &task_cancel)
                    .await
            };
            settle(&task_inner, result);
        });
        inner.lock().expect("job").handle = Some(handle);
        self.insert_job(cancel, inner)
    }

    /// Spawn a push as a background job and return its id at once.
    fn spawn_put(
        &self,
        account: Option<String>,
        sources: Vec<PathBuf>,
        mut put: Put,
        concurrency: Option<usize>,
    ) -> u64 {
        let cancel = CancellationToken::new();
        let inner = Arc::new(Mutex::new(JobInner::new("put", describe_sources(&sources))));
        let task_inner = inner.clone();
        let task_cancel = cancel.clone();
        let ops = self.ops.clone();
        let reporter = fold_reporter(inner.clone());
        let handle = tokio::spawn(async move {
            put.concurrency = match concurrency {
                Some(n) => n.max(1),
                None => ops.default_concurrency(account.as_deref()).await,
            };
            let result = ops
                .put_with_progress(account.as_deref(), &sources, &put, &reporter, &task_cancel)
                .await;
            settle(&task_inner, result);
        });
        inner.lock().expect("job").handle = Some(handle);
        self.insert_job(cancel, inner)
    }
}

/// A short label for a push's local side, for the job listing.
fn describe_sources(sources: &[PathBuf]) -> String {
    match sources {
        [one] => one.display().to_string(),
        many => format!("{} items", many.len()),
    }
}

/// Fold the finished ops outcome into the job: a report (its own `complete` flag and failures ride
/// inside it) or the typed error. A cancelled run names itself `Cancelled`, not `Failed` — the
/// bytes on disk are kept and resumable, the same distinction every face keeps.
fn settle<T: serde::Serialize>(
    inner: &Arc<Mutex<JobInner>>,
    result: terabox_core::error::Result<T>,
) {
    let mut job = inner.lock().expect("job");
    match result {
        Ok(report) => {
            job.status = Status::Completed;
            job.outcome = serde_json::to_value(&report).ok();
        }
        Err(e) => {
            job.status = if matches!(e, TeraBoxError::Cancelled) {
                Status::Cancelled
            } else {
                Status::Failed
            };
            job.error = Some(error_json(&e));
        }
    }
}

/// A reporter that folds each event into the job's progress snapshot. The arithmetic mirrors the
/// CLI bar face (`progress::Bars`): a resumed head start and every chunk advance the position,
/// `Planned` fixes the totals so per-file events move only the position, and a walk that has not
/// ended yet withholds a total rather than guessing one.
fn fold_reporter(inner: Arc<Mutex<JobInner>>) -> Reporter {
    Arc::new(move |event| inner.lock().expect("job").progress.fold(event))
}

// ---- the tool surface -----------------------------------------------------------------------

#[tool_router]
impl TeraboxMcp {
    #[tool(
        description = "List a folder of the signed-in drive. Served from the read cache when fresh, else asked live; the report says which. `live` skips the cache."
    )]
    async fn ls(
        &self,
        Parameters(p): Parameters<LsParams>,
    ) -> std::result::Result<CallToolResult, McpError> {
        let account = Self::account(p.account);
        match self
            .ops
            .read_listing(account.as_deref(), &p.path, p.limit, p.live)
            .await
        {
            Ok(read) => ok(read),
            Err(e) => failed(&e),
        }
    }

    #[tool(
        description = "Search the signed-in drive by name, recursive under `dir` by default. A capped answer says which bound stopped it; `live` skips cached rows."
    )]
    async fn search(
        &self,
        Parameters(p): Parameters<SearchParams>,
    ) -> std::result::Result<CallToolResult, McpError> {
        let account = Self::account(p.account);
        let ask = SearchQuery {
            key: p.key,
            dir: p.dir,
            recursive: !p.no_recursion,
            folders_only: p.folders_only,
            limit: p.limit,
        };
        let silent = terabox_core::progress::silent();
        match self
            .ops
            .read_search(account.as_deref(), &ask, p.live, &silent)
            .await
        {
            Ok(read) => ok(read),
            Err(e) => failed(&e),
        }
    }

    #[tool(
        description = "Read a share link without signing in: its files and folders, bounded by per_dir/depth/max_requests. `password` unlocks a protected link."
    )]
    async fn link(
        &self,
        Parameters(p): Parameters<LinkParams>,
    ) -> std::result::Result<CallToolResult, McpError> {
        match self
            .ops
            .share_ls_with_password(
                &p.link,
                p.password.as_deref(),
                p.per_dir,
                p.depth,
                p.max_requests,
            )
            .await
        {
            Ok(info) => ok(info),
            Err(e) => failed(&e),
        }
    }

    #[tool(
        description = "Fetch a drive path or share link (a folder needs recursive:true). Returns a job_id at once (default concurrency is 4 free, 24 premium); poll job_status for progress and the final report, job_cancel to stop. Pass dry_run:true to inspect the plan directly without creating directories or transferring bytes. Partials stay resumable."
    )]
    async fn get(
        &self,
        Parameters(p): Parameters<GetParams>,
    ) -> std::result::Result<CallToolResult, McpError> {
        let account = Self::account(p.account);
        let fetch = Fetch {
            to: p.to,
            force: p.force,
            recursive: p.recursive,
            allow_root: p.allow_root,
            depth: p.depth,
            concurrency: p
                .concurrency
                .map(|n| n.max(1))
                .unwrap_or(terabox_core::ops::DEFAULT_CONCURRENCY),
            pre_count: p.pre_count,
            spans: p.spans,
            save_to: p.save_to,
            keep_copy: p.keep_copy,
            solve_captcha: !p.no_solve_captcha,
            invoker_handover: false,
        };
        if p.dry_run {
            return match self
                .ops
                .plan_get(
                    account.as_deref(),
                    &p.source,
                    p.password.as_deref(),
                    &fetch,
                    &CancellationToken::new(),
                )
                .await
            {
                Ok(report) => ok(report),
                Err(e) => failed(&e),
            };
        }
        let id = self.spawn_get(account, p.source, fetch, p.password, p.concurrency);
        ok(json!({ "job_id": id }))
    }

    #[tool(
        description = "Upload local files or folder trees into a drive folder (created with parents when missing). Returns a job_id at once (default concurrency is 4 free, 24 premium); poll job_status, job_cancel to stop. Pass dry_run:true to inspect the plan directly without creating folders or sending bytes."
    )]
    async fn put(
        &self,
        Parameters(p): Parameters<PutParams>,
    ) -> std::result::Result<CallToolResult, McpError> {
        let account = Self::account(p.account);
        let put = Put {
            to: p.to,
            force: p.force,
            recursive: p.recursive,
            concurrency: p
                .concurrency
                .map(|n| n.max(1))
                .unwrap_or(terabox_core::ops::DEFAULT_CONCURRENCY),
        };
        if p.dry_run {
            return match self
                .ops
                .plan_put(
                    account.as_deref(),
                    &p.sources,
                    &put,
                    &CancellationToken::new(),
                )
                .await
            {
                Ok(report) => ok(report),
                Err(e) => failed(&e),
            };
        }
        let id = self.spawn_put(account, p.sources, put, p.concurrency);
        ok(json!({ "job_id": id }))
    }

    #[tool(
        description = "Progress and outcome of a get/put job: status (running/completed/failed/cancelled), a progress snapshot, and the final report or typed error once settled."
    )]
    async fn job_status(
        &self,
        Parameters(p): Parameters<JobParams>,
    ) -> std::result::Result<CallToolResult, McpError> {
        let jobs = self.jobs.lock().expect("jobs");
        let Some(job) = jobs.entries.get(&p.job_id) else {
            return Err(McpError::invalid_params(
                format!("no such job: {}", p.job_id),
                None,
            ));
        };
        let inner = job.inner.lock().expect("job");
        ok(json!({
            "job_id": p.job_id,
            "kind": inner.kind,
            "source": inner.source,
            "status": inner.status.as_str(),
            "progress": inner.progress.snapshot(),
            "report": inner.outcome,
            "error": inner.error,
        }))
    }

    #[tool(
        description = "Stop a running get/put job cooperatively. The bytes already on disk are kept and resumable; poll job_status to see it reach cancelled."
    )]
    async fn job_cancel(
        &self,
        Parameters(p): Parameters<JobParams>,
    ) -> std::result::Result<CallToolResult, McpError> {
        let jobs = self.jobs.lock().expect("jobs");
        let Some(job) = jobs.entries.get(&p.job_id) else {
            return Err(McpError::invalid_params(
                format!("no such job: {}", p.job_id),
                None,
            ));
        };
        job.cancel.cancel();
        ok(json!({ "job_id": p.job_id, "cancelling": true }))
    }

    #[tool(
        description = "Delete drive paths; a folder takes everything beneath it. Requires yes:true (there is no terminal to ask on). The drive root is refused outright."
    )]
    async fn del(
        &self,
        Parameters(p): Parameters<DelParams>,
    ) -> std::result::Result<CallToolResult, McpError> {
        // Core's guard first, then the confirmation gate — the same order the CLI keeps, so a
        // refused shape (the root) is named before a missing `yes` would be.
        if let Some(refusal) = terabox_core::ops::delete_guard(&p.paths) {
            return failed(&refusal);
        }
        if !p.yes {
            return failed(&TeraBoxError::ConfirmationRequired);
        }
        let account = Self::account(p.account);
        match self.ops.delete(account.as_deref(), &p.paths).await {
            Ok(report) => ok(report),
            Err(e) => failed(&e),
        }
    }

    #[tool(
        description = "Create a drive folder, with any missing parents. A path the drive already holds is refused by name."
    )]
    async fn mkdir(
        &self,
        Parameters(p): Parameters<MkdirParams>,
    ) -> std::result::Result<CallToolResult, McpError> {
        let account = Self::account(p.account);
        match self.ops.mkdir(account.as_deref(), &p.path).await {
            Ok(report) => ok(report),
            Err(e) => failed(&e),
        }
    }

    #[tool(
        description = "Rename a drive path in place. `newname` is a bare name (no slashes); a name the folder already holds is refused."
    )]
    async fn rename(
        &self,
        Parameters(p): Parameters<RenameParams>,
    ) -> std::result::Result<CallToolResult, McpError> {
        let account = Self::account(p.account);
        match self
            .ops
            .rename(account.as_deref(), &p.path, &p.newname)
            .await
        {
            Ok(report) => ok(report),
            Err(e) => failed(&e),
        }
    }

    #[tool(
        description = "Move one or more drive paths server-side. If dest is an existing folder, each source is moved inside it keeping its basename; for a single source, a non-existent dest is treated as the full target path under an existing parent folder. Collisions and self-nesting are refused before moving."
    )]
    async fn mv(
        &self,
        Parameters(p): Parameters<MvParams>,
    ) -> std::result::Result<CallToolResult, McpError> {
        let account = Self::account(p.account);
        match self.ops.r#move(account.as_deref(), &p.paths, &p.dest).await {
            Ok(report) => ok(report),
            Err(e) => failed(&e),
        }
    }

    #[tool(
        description = "Copy one or more drive paths server-side. If dest is an existing folder, each source is copied inside it keeping its basename; for a single source, a non-existent dest is treated as the full target path under an existing parent folder. Collisions and self-nesting are refused before copying."
    )]
    async fn cp(
        &self,
        Parameters(p): Parameters<CpParams>,
    ) -> std::result::Result<CallToolResult, McpError> {
        let account = Self::account(p.account);
        match self.ops.copy(account.as_deref(), &p.paths, &p.dest).await {
            Ok(report) => ok(report),
            Err(e) => failed(&e),
        }
    }

    #[tool(
        description = "Create one share link over the named drive paths. period is days (7, 30, or 0 for forever); password protects it with a 4-character code."
    )]
    async fn share(
        &self,
        Parameters(p): Parameters<ShareParams>,
    ) -> std::result::Result<CallToolResult, McpError> {
        let account = Self::account(p.account);
        let create = ShareCreate {
            period: p.period,
            password: p.password,
        };
        match self
            .ops
            .share_create(account.as_deref(), &p.paths, &create)
            .await
        {
            Ok(created) => ok(created),
            Err(e) => failed(&e),
        }
    }

    #[tool(
        description = "Save a share link's files directly into your drive without downloading locally. `to` defaults to the active profile's save_to, then /terabox-rs."
    )]
    async fn share_save(
        &self,
        Parameters(p): Parameters<ShareSaveParams>,
    ) -> std::result::Result<CallToolResult, McpError> {
        let account = Self::account(p.account);
        let silent = terabox_core::progress::silent();
        let cancel = CancellationToken::new();
        match self
            .ops
            .share_save_to_drive(
                account.as_deref(),
                &p.link,
                p.password.as_deref(),
                p.to.as_deref(),
                !p.no_solve_captcha,
                &silent,
                &cancel,
            )
            .await
        {
            Ok(report) => ok(report),
            Err(e) => failed(&e),
        }
    }

    #[tool(
        description = "List share links created by the active account. Set active:true to keep only currently active links."
    )]
    async fn share_list(
        &self,
        Parameters(p): Parameters<ShareListParams>,
    ) -> std::result::Result<CallToolResult, McpError> {
        let account = Self::account(p.account);
        match self.ops.share_list(account.as_deref(), p.limit).await {
            Ok(mut report) => {
                if p.active {
                    report.shares.retain(|s| s.active);
                }
                ok(report)
            }
            Err(e) => failed(&e),
        }
    }

    #[tool(description = "Cancel/revoke created share links by share_id. Requires yes:true.")]
    async fn share_cancel(
        &self,
        Parameters(p): Parameters<ShareCancelParams>,
    ) -> std::result::Result<CallToolResult, McpError> {
        if let Some(refusal) = terabox_core::ops::share_ids_guard(&p.share_ids) {
            return failed(&refusal);
        }
        if !p.yes {
            return failed(&TeraBoxError::ConfirmationRequired);
        }
        let account = Self::account(p.account);
        match self
            .ops
            .share_cancel(account.as_deref(), &p.share_ids)
            .await
        {
            Ok(report) => ok(report),
            Err(e) => failed(&e),
        }
    }

    #[tool(
        description = "List items in the account's recycle bin (newest first), returning fs_id, path, size, deletion timestamp, and days remaining."
    )]
    async fn trash_list(
        &self,
        Parameters(p): Parameters<TrashListParams>,
    ) -> std::result::Result<CallToolResult, McpError> {
        let account = Self::account(p.account);
        match self.ops.trash_list(account.as_deref(), p.limit).await {
            Ok(entries) => ok(json!({ "entries": entries })),
            Err(e) => failed(&e),
        }
    }

    #[tool(
        description = "Restore items from the recycle bin by fs_id back to their original drive paths."
    )]
    async fn trash_restore(
        &self,
        Parameters(p): Parameters<TrashRestoreParams>,
    ) -> std::result::Result<CallToolResult, McpError> {
        let account = Self::account(p.account);
        match self.ops.trash_restore(account.as_deref(), &p.fs_ids).await {
            Ok(report) => ok(report),
            Err(e) => failed(&e),
        }
    }

    #[tool(
        description = "Permanently delete items from the recycle bin by fs_id. Requires yes:true."
    )]
    async fn trash_delete(
        &self,
        Parameters(p): Parameters<TrashDeleteParams>,
    ) -> std::result::Result<CallToolResult, McpError> {
        if let Some(refusal) = terabox_core::ops::trash_ids_guard(&p.fs_ids) {
            return failed(&refusal);
        }
        if !p.yes {
            return failed(&TeraBoxError::ConfirmationRequired);
        }
        let account = Self::account(p.account);
        match self.ops.trash_delete(account.as_deref(), &p.fs_ids).await {
            Ok(report) => ok(report),
            Err(e) => failed(&e),
        }
    }

    #[tool(description = "Empty the entire recycle bin permanently. Requires yes:true.")]
    async fn trash_clear(
        &self,
        Parameters(p): Parameters<TrashClearParams>,
    ) -> std::result::Result<CallToolResult, McpError> {
        if !p.yes {
            return failed(&TeraBoxError::ConfirmationRequired);
        }
        let account = Self::account(p.account);
        match self.ops.trash_clear(account.as_deref()).await {
            Ok(report) => ok(report),
            Err(e) => failed(&e),
        }
    }

    #[tool(description = "Count files, folders, and total bytes under a drive folder.")]
    async fn du(
        &self,
        Parameters(p): Parameters<DuParams>,
    ) -> std::result::Result<CallToolResult, McpError> {
        let account = Self::account(p.account);
        let cancel = CancellationToken::new();
        match self
            .ops
            .count_folder(account.as_deref(), &p.path, &cancel)
            .await
        {
            Ok(report) => ok(report),
            Err(e) => failed(&e),
        }
    }

    #[tool(
        description = "Find duplicate files (by exact size and MD5) in a drive folder. Use `del` with `yes:true` to remove unwanted copies."
    )]
    async fn dupes(
        &self,
        Parameters(p): Parameters<DupesParams>,
    ) -> std::result::Result<CallToolResult, McpError> {
        let account = Self::account(p.account);
        let cancel = CancellationToken::new();
        match self
            .ops
            .scan_dupes(account.as_deref(), &p.path, p.recursive, &cancel)
            .await
        {
            Ok(report) => ok(report),
            Err(e) => failed(&e),
        }
    }

    #[tool(
        description = "List every incomplete download and upload left in the state dir, newest activity first."
    )]
    async fn transfers_list(&self) -> std::result::Result<CallToolResult, McpError> {
        ok(self.ops.transfers())
    }

    #[tool(
        description = "Delete incomplete downloads and uploads whose last activity is older than older_than (e.g. 7d, 12h, 90m, 45s). force also removes a merely-complete partial."
    )]
    async fn transfers_clean(
        &self,
        Parameters(p): Parameters<TransfersCleanParams>,
    ) -> std::result::Result<CallToolResult, McpError> {
        let older_than = match crate::parse_age(&p.older_than) {
            Ok(age) => age,
            Err(e) => return Err(McpError::invalid_params(e, None)),
        };
        let plan = self.ops.transfers_prune_plan(older_than, p.force);
        let keys: Vec<String> = plan.removed.iter().map(|job| job.key.clone()).collect();
        match self.ops.transfers_prune(&keys) {
            Ok(()) => ok(plan),
            Err(e) => failed(&e),
        }
    }

    #[tool(
        description = "Drop cached listings: every account's, or one profile's share. The report counts by account, never a drive path."
    )]
    async fn cache_clear(
        &self,
        Parameters(p): Parameters<CacheClearParams>,
    ) -> std::result::Result<CallToolResult, McpError> {
        match self.ops.cache_clear(p.name.as_deref()) {
            Ok(cleared) => ok(cleared),
            Err(e) => failed(&e),
        }
    }

    #[tool(
        description = "Identity, tier, quota and session validity for one profile, or every registered profile with all:true."
    )]
    async fn auth_status(
        &self,
        Parameters(p): Parameters<AuthStatusParams>,
    ) -> std::result::Result<CallToolResult, McpError> {
        let account = Self::account(p.account);
        if p.all {
            match self.ops.auth_status_all().await {
                Ok(rows) => ok(crate::status_rows(&rows)),
                Err(e) => failed(&e),
            }
        } else {
            match self.ops.auth_status(account.as_deref()).await {
                Ok(status) => ok(status),
                Err(e) => failed(&e),
            }
        }
    }

    #[tool(
        description = "Every registered profile: name, masked account, secret store, session age, and which is active. Reads the registry only — no server calls."
    )]
    async fn auth_list(&self) -> std::result::Result<CallToolResult, McpError> {
        match self.ops.auth_list() {
            Ok(infos) => {
                let rows: Vec<crate::ProfileRow> =
                    infos.iter().map(crate::ProfileRow::new).collect();
                ok(rows)
            }
            Err(e) => failed(&e),
        }
    }

    #[tool(description = "Make a registered profile the active one.")]
    async fn auth_switch(
        &self,
        Parameters(p): Parameters<AuthSwitchParams>,
    ) -> std::result::Result<CallToolResult, McpError> {
        match self.ops.auth_switch(&p.name) {
            Ok(name) => ok(json!({ "active": name })),
            Err(e) => failed(&e),
        }
    }

    #[tool(
        description = "Forget a profile and delete its session and stored password. No name means the active profile; all:true means every one."
    )]
    async fn auth_logout(
        &self,
        Parameters(p): Parameters<AuthLogoutParams>,
    ) -> std::result::Result<CallToolResult, McpError> {
        let account = Self::account(p.account);
        match self
            .ops
            .auth_logout(p.name.as_deref().or(account.as_deref()), p.all)
        {
            Ok(removed) => ok(json!({ "logged_out": removed })),
            Err(e) => failed(&e),
        }
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for TeraboxMcp {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("terabox", env!("CARGO_PKG_VERSION")))
            .with_instructions(INSTRUCTIONS.to_string())
    }
}

// ---- result shaping -------------------------------------------------------------------------

/// A successful tool result: the ops payload as structured content, with the same JSON as a text
/// block so a client that reads only `content` sees exactly what `--json` would print.
fn ok(data: impl serde::Serialize) -> std::result::Result<CallToolResult, McpError> {
    let value = serde_json::to_value(data)
        .map_err(|e| McpError::internal_error(format!("serialize result: {e}"), None))?;
    Ok(result(value, false))
}

/// A failed tool: MCP `isError` carrying the same `{kind, message, hint}` object `--json` emits.
/// A tool-level error (the call ran and the service refused), not a protocol error, so the caller
/// sees the kind and the hint and can act on them.
fn failed(e: &TeraBoxError) -> std::result::Result<CallToolResult, McpError> {
    Ok(result(error_json(e), true))
}

fn error_json(e: &TeraBoxError) -> Value {
    json!({ "kind": e.kind(), "message": e.to_string(), "hint": e.hint() })
}

fn result(value: Value, is_error: bool) -> CallToolResult {
    let text = serde_json::to_string(&value).unwrap_or_default();
    let mut r = if is_error {
        CallToolResult::error(vec![ContentBlock::text(text)])
    } else {
        CallToolResult::success(vec![ContentBlock::text(text)])
    };
    r.structured_content = Some(value);
    r
}

// ---- the background job registry ------------------------------------------------------------

/// Cap on settled jobs kept in memory so a long-lived server does not grow without bound.
/// Running jobs are never evicted.
const MAX_SETTLED_JOBS: usize = 256;

struct Jobs {
    next_id: u64,
    entries: HashMap<u64, Job>,
}

impl Default for Jobs {
    fn default() -> Self {
        Self {
            next_id: 1,
            entries: HashMap::new(),
        }
    }
}

impl Jobs {
    fn prune_settled(&mut self) {
        let mut settled: Vec<u64> = self
            .entries
            .iter()
            .filter_map(|(&id, job)| {
                let status = job.inner.lock().expect("job").status;
                (status != Status::Running).then_some(id)
            })
            .collect();
        if settled.len() <= MAX_SETTLED_JOBS {
            return;
        }
        settled.sort_unstable();
        let excess = settled.len() - MAX_SETTLED_JOBS;
        for id in settled.into_iter().take(excess) {
            self.entries.remove(&id);
        }
    }
}

#[derive(Clone)]
struct Job {
    cancel: CancellationToken,
    inner: Arc<Mutex<JobInner>>,
}

struct JobInner {
    kind: &'static str,
    source: String,
    status: Status,
    progress: Progress,
    /// The finished report, serialized as `--json` would (its `complete` flag and failures inside).
    outcome: Option<Value>,
    /// The typed error, when the run failed or was cancelled.
    error: Option<Value>,
    handle: Option<tokio::task::JoinHandle<()>>,
}

impl JobInner {
    fn new(kind: &'static str, source: String) -> Self {
        Self {
            kind,
            source,
            status: Status::Running,
            progress: Progress::default(),
            outcome: None,
            error: None,
            handle: None,
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Status {
    Running,
    Completed,
    Failed,
    Cancelled,
}

impl Status {
    fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }
}

/// The counters a progress snapshot is built from. The fold mirrors the CLI bar face's arithmetic
/// (see `fold_reporter`); only the numbers are kept here, no bars.
#[derive(Default)]
struct Progress {
    planned: bool,
    final_total: bool,
    files_seen: u64,
    declared: u64,
    planned_files: u64,
    planned_bytes: u64,
    on_disk: u64,
    settled: u64,
    in_flight: u64,
    failures: u64,
}

impl Progress {
    fn fold(&mut self, event: Event) {
        match event {
            Event::Kind { folder, .. } => self.final_total = !folder,
            Event::Planned { files, bytes } => {
                self.planned_files = files as u64;
                self.planned_bytes = bytes;
                self.planned = true;
                self.final_total = true;
            }
            Event::Started {
                size, resumed_from, ..
            } => {
                if !self.planned {
                    self.files_seen += 1;
                    if let Some(size) = size {
                        self.declared += size;
                    }
                }
                self.on_disk += resumed_from;
                self.in_flight += 1;
            }
            Event::Chunk { bytes, .. } => self.on_disk += bytes,
            Event::Fetched { outcome, .. } => {
                if outcome.disposition == terabox_core::transfer::Disposition::AlreadyComplete {
                    self.on_disk += outcome.bytes;
                    if !self.planned {
                        self.declared += outcome.bytes;
                        self.files_seen += 1;
                    }
                }
                self.settled += 1;
                self.in_flight = self.in_flight.saturating_sub(1);
            }
            Event::Uploaded { .. } => {
                self.settled += 1;
                self.in_flight = self.in_flight.saturating_sub(1);
            }
            Event::Failed { id, .. } => {
                self.settled += 1;
                self.failures += 1;
                if id.is_some() {
                    self.in_flight = self.in_flight.saturating_sub(1);
                }
            }
            Event::Cancelled { id } => {
                if id.is_some() {
                    self.in_flight = self.in_flight.saturating_sub(1);
                }
            }
            Event::Skipped { bytes, .. } => {
                self.settled += 1;
                self.on_disk += bytes;
                if !self.planned {
                    self.files_seen += 1;
                    self.declared += bytes;
                }
            }
            Event::Done => self.final_total = true,
            Event::Destination { .. } | Event::Note { .. } | Event::Notice { .. } => {}
        }
    }

    /// A total is stated only once it is final (a plan arrived, the walk ended, or a single file
    /// was named); while the walk is still finding files, the total is withheld rather than guessed.
    fn snapshot(&self) -> Value {
        let (files_total, bytes_total) = if self.planned {
            (Some(self.planned_files), Some(self.planned_bytes))
        } else if self.final_total {
            (Some(self.files_seen), Some(self.declared))
        } else {
            (None, None)
        };
        json!({
            "files_done": self.settled,
            "files_total": files_total,
            "bytes_done": self.on_disk,
            "bytes_total": bytes_total,
            "in_flight": self.in_flight,
            "failures": self.failures,
        })
    }
}

// ---- tool parameters ------------------------------------------------------------------------
// Defaults mirror the CLI's clap defaults so a tool call with the same arguments behaves the same.

fn d_path() -> String {
    "/".to_string()
}
fn d_limit() -> u32 {
    200
}
fn d_spans() -> usize {
    terabox_core::ops::DEFAULT_SPANS
}
fn d_per_dir() -> u32 {
    5
}
fn d_depth() -> u32 {
    2
}
fn d_max_requests() -> u32 {
    40
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct LsParams {
    /// Account profile to act as; omitted uses TERABOX_ACCOUNT then the active profile.
    #[serde(default)]
    pub account: Option<String>,
    /// Drive path to list; a leading slash is added when omitted.
    #[serde(default = "d_path")]
    pub path: String,
    /// Maximum entries to return.
    #[serde(default = "d_limit")]
    pub limit: u32,
    /// Ask the drive and skip the cached listing.
    #[serde(default)]
    pub live: bool,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct SearchParams {
    #[serde(default)]
    pub account: Option<String>,
    /// The name text to search for.
    pub key: String,
    /// Drive folder to search under.
    #[serde(default = "d_path")]
    pub dir: String,
    /// Search only the named folder, not the folders beneath it.
    #[serde(default)]
    pub no_recursion: bool,
    /// Restrict matches to folders.
    #[serde(default)]
    pub folders_only: bool,
    #[serde(default = "d_limit")]
    pub limit: u32,
    /// Skip rows derived from cached listings.
    #[serde(default)]
    pub live: bool,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct LinkParams {
    /// Share link, `?surl=` form, or bare code.
    pub link: String,
    /// Entries to preview per folder.
    #[serde(default = "d_per_dir")]
    pub per_dir: u32,
    /// Folder levels to expand below the root.
    #[serde(default = "d_depth")]
    pub depth: u32,
    /// Folder listings to make in total.
    #[serde(default = "d_max_requests")]
    pub max_requests: u32,
    /// Password for a protected share (4 letters/digits).
    #[serde(default)]
    pub password: Option<String>,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct GetParams {
    #[serde(default)]
    pub account: Option<String>,
    /// Drive path to download, or an http(s) share link.
    pub source: String,
    /// Directory to write into; omitted uses the configured target dir.
    #[serde(default)]
    pub to: Option<PathBuf>,
    /// Re-fetch over a file that is already complete.
    #[serde(default)]
    pub force: bool,
    /// Fetch a folder's files; a folder is refused without this.
    #[serde(default)]
    pub recursive: bool,
    /// Let the source be the drive root (only with recursive).
    #[serde(default)]
    pub allow_root: bool,
    /// Folder levels to descend beneath the source.
    #[serde(default)]
    pub depth: Option<usize>,
    /// Files to fetch at once. Defaults to 4 on free/unknown accounts and 12 on premium accounts.
    #[serde(default)]
    pub concurrency: Option<usize>,
    /// Count the whole tree before fetching so totals are exact from the first tick.
    #[serde(default)]
    pub pre_count: bool,
    /// Fetch each large file in this many byte spans at once.
    #[serde(default = "d_spans")]
    pub spans: usize,
    /// Drive folder a share's files are staged into.
    #[serde(default)]
    pub save_to: Option<String>,
    /// Leave the staged drive copy of a share download behind.
    #[serde(default)]
    pub keep_copy: bool,
    /// Do not answer the server's anti-bot drag challenge for a share save.
    #[serde(default)]
    pub no_solve_captcha: bool,
    /// Password for a protected share link (4 letters/digits).
    #[serde(default)]
    pub password: Option<String>,
    /// Plan what would be downloaded, skipped, created, or collide without writing files.
    #[serde(default)]
    pub dry_run: bool,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct PutParams {
    #[serde(default)]
    pub account: Option<String>,
    /// Local files or folders to upload.
    pub sources: Vec<PathBuf>,
    /// Drive folder to write into; omitted means the drive root.
    #[serde(default)]
    pub to: Option<String>,
    /// Send even when the destination holds that name with a different length.
    #[serde(default)]
    pub force: bool,
    /// Upload a folder's contents, reproducing its tree.
    #[serde(default)]
    pub recursive: bool,
    /// Files to upload at once. Defaults to 4 on free/unknown accounts and 12 on premium accounts.
    #[serde(default)]
    pub concurrency: Option<usize>,
    /// Plan what would be uploaded, skipped, created, or collide without creating folders or sending bytes.
    #[serde(default)]
    pub dry_run: bool,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct JobParams {
    /// The job_id returned by get or put.
    pub job_id: u64,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct DelParams {
    #[serde(default)]
    pub account: Option<String>,
    /// Drive paths to delete; a folder takes everything beneath it.
    pub paths: Vec<String>,
    /// Authorise the delete. Obligatory: there is no terminal to ask on.
    #[serde(default)]
    pub yes: bool,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct MkdirParams {
    #[serde(default)]
    pub account: Option<String>,
    /// Drive path to create.
    pub path: String,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct RenameParams {
    #[serde(default)]
    pub account: Option<String>,
    /// Drive path to rename.
    pub path: String,
    /// The new bare name — no slashes.
    pub newname: String,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct MvParams {
    #[serde(default)]
    pub account: Option<String>,
    /// Drive paths to move (one or more).
    pub paths: Vec<String>,
    /// Destination folder (or full new target path when moving a single source).
    pub dest: String,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct CpParams {
    #[serde(default)]
    pub account: Option<String>,
    /// Drive paths to copy (one or more).
    pub paths: Vec<String>,
    /// Destination folder (or full new target path when copying a single source).
    pub dest: String,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct ShareParams {
    #[serde(default)]
    pub account: Option<String>,
    /// Drive paths to share; several ride one link.
    pub paths: Vec<String>,
    /// Days the link lives: 7, 30, or 0 for forever.
    #[serde(default)]
    pub period: u32,
    /// Protect the link with a 4-letter/digit access code.
    #[serde(default)]
    pub password: Option<String>,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct ShareSaveParams {
    #[serde(default)]
    pub account: Option<String>,
    /// Share link, `?surl=` form, or bare code.
    pub link: String,
    /// Drive folder to save into; omitted uses the profile's `save_to`, then `/terabox-rs`.
    #[serde(default)]
    pub to: Option<String>,
    /// Password for a protected share link (4 letters/digits). Overrides `?pwd=`.
    #[serde(default)]
    pub password: Option<String>,
    /// Do not answer the server's anti-bot drag challenge when a share save demands one.
    #[serde(default)]
    pub no_solve_captcha: bool,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct ShareListParams {
    #[serde(default)]
    pub account: Option<String>,
    /// Maximum share records to return.
    #[serde(default = "d_limit")]
    pub limit: u32,
    /// Return only currently active links.
    #[serde(default)]
    pub active: bool,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct ShareCancelParams {
    #[serde(default)]
    pub account: Option<String>,
    /// Share IDs returned by share_list.
    pub share_ids: Vec<u64>,
    /// Authorise cancelling the share links. Obligatory.
    #[serde(default)]
    pub yes: bool,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct TrashListParams {
    #[serde(default)]
    pub account: Option<String>,
    /// Maximum recycle bin items to return.
    #[serde(default = "d_limit")]
    pub limit: u32,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct TrashRestoreParams {
    #[serde(default)]
    pub account: Option<String>,
    /// Recycle bin fs_id values returned by trash_list.
    pub fs_ids: Vec<u64>,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct TrashDeleteParams {
    #[serde(default)]
    pub account: Option<String>,
    /// Recycle bin fs_id values returned by trash_list.
    pub fs_ids: Vec<u64>,
    /// Authorise permanent deletion. Obligatory.
    #[serde(default)]
    pub yes: bool,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct TrashClearParams {
    #[serde(default)]
    pub account: Option<String>,
    /// Authorise emptying the entire recycle bin. Obligatory.
    #[serde(default)]
    pub yes: bool,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct DuParams {
    #[serde(default)]
    pub account: Option<String>,
    /// Drive path to measure; a leading slash is added when omitted.
    #[serde(default = "d_path")]
    pub path: String,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct DupesParams {
    #[serde(default)]
    pub account: Option<String>,
    /// Drive folder to scan; a leading slash is added when omitted.
    #[serde(default = "d_path")]
    pub path: String,
    /// Scan subfolders recursively.
    #[serde(default)]
    pub recursive: bool,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct TransfersCleanParams {
    /// Prune partials older than this age: 7d, 12h, 90m, 45s. 0 is rejected.
    pub older_than: String,
    /// Also remove a partial that is merely complete.
    #[serde(default)]
    pub force: bool,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct CacheClearParams {
    /// Profile whose listings to drop; omitted drops the whole store.
    #[serde(default)]
    pub name: Option<String>,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct AuthStatusParams {
    #[serde(default)]
    pub account: Option<String>,
    /// Report on every registered profile, each with its own answer.
    #[serde(default)]
    pub all: bool,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct AuthSwitchParams {
    /// The registered profile to make active.
    pub name: String,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct AuthLogoutParams {
    #[serde(default)]
    pub account: Option<String>,
    /// Profile to forget; omitted means the active profile.
    #[serde(default)]
    pub name: Option<String>,
    /// Log out of every registered profile.
    #[serde(default)]
    pub all: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use rmcp::RoleClient;
    use rmcp::model::{CallToolRequestParams, object};
    use rmcp::service::RunningService;
    use terabox_core::config::Config;
    use terabox_core::secrets::{SecretStore, StoredSession};
    use terabox_core::wire::endpoints::Endpoints;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn paths(tag: &str) -> Paths {
        static NO_KEYRING: std::sync::Once = std::sync::Once::new();
        NO_KEYRING.call_once(|| unsafe { std::env::set_var("TERABOX_NO_KEYRING", "1") });
        let root = std::env::temp_dir().join(format!("terabox-mcp-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        Paths {
            config_dir: root.join("config"),
            state_dir: root.join("state"),
            challenges_dir: root.join("state/challenges"),
            session_file: root.join("config/session.json"),
            config_file: root.join("config/config.toml"),
            defaults_file: root.join("config/defaults.toml"),
            system_config_file: root.join("system.toml"),
            no_keyring: true,
        }
    }

    fn registry(paths: &Paths, profiles: &[(&str, &str)], active: Option<&str>) {
        let mut config = Config::default();
        for (name, email) in profiles {
            config.upsert(name, email);
        }
        if let Some(name) = active {
            config.set_active(name);
        }
        config.save(paths).expect("save registry");
    }

    fn seed_session(paths: &Paths, email: &str) {
        SecretStore::File(paths.session_file.clone())
            .save_session(&StoredSession {
                email: email.to_string(),
                cookies: std::collections::BTreeMap::from([(
                    "ndus".to_string(),
                    "TOKEN".to_string(),
                )]),
                saved_at: 1_700_000_000,
            })
            .expect("seed session");
    }

    async fn ops_at(paths: Paths, host: &str) -> Arc<Ops> {
        Arc::new(
            Ops::with_endpoints(
                paths,
                Endpoints {
                    host: host.parse().expect("mock url"),
                },
                None,
            )
            .await
            .expect("ops"),
        )
    }

    /// A client connected to a fresh server over an in-process duplex, plus the server task.
    async fn connect(
        ops: Arc<Ops>,
    ) -> (RunningService<RoleClient, ()>, tokio::task::JoinHandle<()>) {
        let (server_io, client_io) = tokio::io::duplex(64 * 1024);
        let server = TeraboxMcp::new(ops);
        let task = tokio::spawn(async move {
            let running = server.serve(server_io).await.expect("serve");
            let _ = running.waiting().await;
        });
        let client = ().serve(client_io).await.expect("client");
        (client, task)
    }

    async fn call(
        client: &RunningService<RoleClient, ()>,
        name: &str,
        args: Value,
    ) -> CallToolResult {
        client
            .call_tool(CallToolRequestParams::new(name.to_string()).with_arguments(object(args)))
            .await
            .expect("tool call")
    }

    fn structured(r: &CallToolResult) -> Value {
        r.structured_content.clone().expect("structured content")
    }

    async fn shutdown(
        client: RunningService<RoleClient, ()>,
        task: tokio::task::JoinHandle<()>,
        paths: &Paths,
    ) {
        let _ = client.cancel().await;
        let _ = task.await;
        let _ = std::fs::remove_dir_all(&paths.config_dir);
        let _ = std::fs::remove_dir_all(&paths.state_dir);
    }

    #[tokio::test]
    async fn lists_the_tool_surface_with_schemas() {
        let p = paths("tools");
        let ops = Arc::new(Ops::new(p.clone(), None).await.expect("ops"));
        let (client, task) = connect(ops).await;
        let tools = client
            .list_tools(Default::default())
            .await
            .expect("list_tools");
        let names: Vec<&str> = tools.tools.iter().map(|t| t.name.as_ref()).collect();
        for expected in [
            "ls",
            "search",
            "link",
            "get",
            "put",
            "job_status",
            "job_cancel",
            "del",
            "mkdir",
            "rename",
            "mv",
            "cp",
            "share",
            "share_save",
            "share_list",
            "share_cancel",
            "trash_list",
            "trash_restore",
            "trash_delete",
            "trash_clear",
            "du",
            "dupes",
            "transfers_list",
            "transfers_clean",
            "cache_clear",
            "auth_status",
            "auth_list",
            "auth_switch",
            "auth_logout",
        ] {
            assert!(
                names.contains(&expected),
                "missing tool {expected}; got {names:?}"
            );
        }
        let ls = tools
            .tools
            .iter()
            .find(|t| t.name == "ls")
            .expect("ls tool");
        let props = ls
            .input_schema
            .get("properties")
            .and_then(|v| v.as_object())
            .expect("ls properties");
        assert!(
            props.contains_key("path")
                && props.contains_key("account")
                && props.contains_key("limit")
        );
        shutdown(client, task, &p).await;
    }

    #[tokio::test]
    async fn ls_without_a_session_carries_the_typed_error() {
        let p = paths("auth");
        let ops = Arc::new(Ops::new(p.clone(), None).await.expect("ops"));
        let (client, task) = connect(ops).await;
        let r = call(&client, "ls", json!({"path": "/"})).await;
        assert_eq!(r.is_error, Some(true));
        let e = structured(&r);
        assert_eq!(e["kind"], "AuthRequired");
        assert_eq!(e["hint"], "run `terabox auth login`");
        assert!(
            e["message"]
                .as_str()
                .expect("message")
                .contains("not authenticated")
        );
        shutdown(client, task, &p).await;
    }

    #[tokio::test]
    async fn del_without_yes_is_refused_before_any_delete() {
        let p = paths("del-yes");
        let ops = Arc::new(Ops::new(p.clone(), None).await.expect("ops"));
        let (client, task) = connect(ops).await;
        let r = call(&client, "del", json!({"paths": ["/x"], "yes": false})).await;
        assert_eq!(r.is_error, Some(true));
        assert_eq!(structured(&r)["kind"], "ConfirmationRequired");
        shutdown(client, task, &p).await;
    }

    #[tokio::test]
    async fn del_of_the_root_is_refused_outright() {
        let p = paths("del-root");
        let ops = Arc::new(Ops::new(p.clone(), None).await.expect("ops"));
        let (client, task) = connect(ops).await;
        let r = call(&client, "del", json!({"paths": ["/"], "yes": true})).await;
        assert_eq!(r.is_error, Some(true));
        assert_eq!(structured(&r)["kind"], "DriveRoot");
        shutdown(client, task, &p).await;
    }

    #[tokio::test]
    async fn naming_an_unregistered_profile_is_named() {
        let p = paths("ghost");
        registry(&p, &[("work", "me@work.com")], Some("work"));
        let ops = Arc::new(Ops::new(p.clone(), None).await.expect("ops"));
        let (client, task) = connect(ops).await;
        let r = call(&client, "ls", json!({"path": "/", "account": "ghost"})).await;
        assert_eq!(r.is_error, Some(true));
        assert_eq!(structured(&r)["kind"], "NoSuchAccount");
        shutdown(client, task, &p).await;
    }

    #[tokio::test]
    async fn ls_roundtrips_a_live_listing() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/list"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"errno": 0, "list": [
                    {"server_filename": "a.bin", "path": "/a.bin", "isdir": 0, "size": 3},
                    {"server_filename": "docs", "path": "/docs", "isdir": 1, "size": 0}
                ]})),
            )
            .mount(&server)
            .await;
        let p = paths("ls-live");
        registry(&p, &[("work", "me@work.com")], Some("work"));
        seed_session(&p, "me@work.com");
        let ops = ops_at(p.clone(), &server.uri()).await;
        let (client, task) = connect(ops).await;
        let r = call(&client, "ls", json!({"path": "/", "live": true})).await;
        assert_ne!(r.is_error, Some(true), "ls failed: {:?}", structured(&r));
        let s = structured(&r).to_string();
        assert!(
            s.contains("a.bin") && s.contains("docs"),
            "listing rows missing: {s}"
        );
        shutdown(client, task, &p).await;
    }

    #[tokio::test]
    async fn a_get_job_runs_then_cancels_resumably() {
        let server = MockServer::start().await;
        // filemetas delays so the job is observably running before the cancel; once it answers, the
        // transfer engine's own pre-cancel check stops the run as `Cancelled`, keeping the partial.
        Mock::given(method("GET"))
            .and(path("/api/filemetas"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_delay(std::time::Duration::from_secs(3))
                    .set_body_json(json!({"errno": 0, "info": [{
                        "errno": 0, "fs_id": 1, "server_filename": "a.bin", "path": "/a.bin",
                        "size": 100, "isdir": 0, "dlink": "http://127.0.0.1:1/dlink"
                    }]})),
            )
            .mount(&server)
            .await;
        let p = paths("get-cancel");
        registry(&p, &[("work", "me@work.com")], Some("work"));
        seed_session(&p, "me@work.com");
        let ops = ops_at(p.clone(), &server.uri()).await;
        let (client, task) = connect(ops).await;
        let out = p.state_dir.join("out");
        let r = call(
            &client,
            "get",
            json!({"source": "/a.bin", "to": out.to_str().expect("out path")}),
        )
        .await;
        assert_ne!(r.is_error, Some(true), "get failed: {:?}", structured(&r));
        let job_id = structured(&r)["job_id"].as_u64().expect("job_id");
        assert!(job_id >= 1, "job_id starts at 1, got {job_id}");

        let running = call(&client, "job_status", json!({"job_id": job_id})).await;
        assert_eq!(structured(&running)["status"], "running");

        let c = call(&client, "job_cancel", json!({"job_id": job_id})).await;
        assert_ne!(c.is_error, Some(true));

        let mut status = String::new();
        for _ in 0..40 {
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            let s = call(&client, "job_status", json!({"job_id": job_id})).await;
            status = structured(&s)["status"]
                .as_str()
                .expect("status")
                .to_string();
            if status == "cancelled" {
                break;
            }
        }
        assert_eq!(
            status, "cancelled",
            "the cancelled run names itself, keeping its partial"
        );
        shutdown(client, task, &p).await;
    }

    #[tokio::test]
    async fn get_and_put_dry_run_return_plan_directly_without_jobs_or_transfers() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/filemetas"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "errno": 0,
                "info": [{"path": "/a.bin", "isdir": 0, "size": 42}]
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/list"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "errno": 0,
                "list": []
            })))
            .mount(&server)
            .await;

        let p = paths("dry-run-mcp");
        registry(&p, &[("work", "me@work.com")], Some("work"));
        seed_session(&p, "me@work.com");
        let ops = ops_at(p.clone(), &server.uri()).await;
        let (client, task) = connect(ops).await;

        let out = p.state_dir.join("out");
        let get_res = call(
            &client,
            "get",
            json!({
                "source": "/a.bin",
                "to": out.to_str().expect("out path"),
                "dry_run": true
            }),
        )
        .await;
        assert_ne!(
            get_res.is_error,
            Some(true),
            "get dry_run failed: {:?}",
            structured(&get_res)
        );
        let get_body = structured(&get_res);
        assert!(
            get_body.get("job_id").is_none(),
            "dry_run must not spawn a job: {get_body}"
        );
        assert_eq!(get_body["direction"], "download");
        assert_eq!(get_body["transfer_files"], 1);
        assert_eq!(get_body["transfer_bytes"], 42);
        assert!(!out.exists(), "dry_run must not create local output dir");

        let src_dir = p.state_dir.join("src");
        std::fs::create_dir_all(&src_dir).expect("src dir");
        let local_file = src_dir.join("up.bin");
        std::fs::write(&local_file, b"hello!").expect("write local");

        let put_res = call(
            &client,
            "put",
            json!({
                "sources": [local_file.to_str().expect("local path")],
                "to": "/uploads",
                "dry_run": true
            }),
        )
        .await;
        assert_ne!(
            put_res.is_error,
            Some(true),
            "put dry_run failed: {:?}",
            structured(&put_res)
        );
        let put_body = structured(&put_res);
        assert!(
            put_body.get("job_id").is_none(),
            "dry_run must not spawn a job: {put_body}"
        );
        assert_eq!(put_body["direction"], "upload");
        assert_eq!(put_body["transfer_files"], 1);
        assert_eq!(put_body["transfer_bytes"], 6);
        assert_eq!(put_body["folders_to_create"], json!(["/uploads"]));

        let seen = server.received_requests().await.expect("requests");
        assert!(
            seen.iter().all(|r| {
                !matches!(
                    r.url.path(),
                    "/api/create"
                        | "/api/precreate"
                        | "/rest/2.0/pcs/file"
                        | "/rest/2.0/pcs/superfile2"
                ) && !r.url.query_pairs().any(|(k, v)| k == "dlink" && v == "1")
            }),
            "dry_run must make zero mutating or dlink calls: {seen:?}"
        );
        shutdown(client, task, &p).await;
    }

    #[tokio::test]
    async fn trash_and_share_management_tools_enforce_yes_and_roundtrip() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/recycle/list"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "errno": 0,
                "total": 0,
                "list": [{
                    "fs_id": 42,
                    "server_filename": "old.txt",
                    "path": "/old.txt",
                    "isdir": 0,
                    "size": 128,
                    "leftTime": 28,
                    "server_mtime": 1700000000
                }]
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/recycle/restore"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"errno": 0, "taskid": 1})),
            )
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/recycle/delete"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"errno": 0, "taskid": 2})),
            )
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/recycle/clear"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"errno": 0, "taskid": 3})),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/share/teratransfer/sharelist"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "errno": 0,
                "data": {
                    "Page": 1,
                    "Total": 1,
                    "share_list": [{
                        "share_id": 999,
                        "name": "pack",
                        "surl": "https://1024terabox.com/s/1abc",
                        "passwd": "",
                        "ctime": 1700000000,
                        "expired_day": 0,
                        "expired_type": -1,
                        "file_cnt": 2,
                        "size": 512,
                        "status": 0,
                        "is_pay_link": false
                    }]
                }
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/share/cancel"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"errno": 0})))
            .mount(&server)
            .await;

        let p = paths("trash-share-mcp");
        registry(&p, &[("work", "me@work.com")], Some("work"));
        seed_session(&p, "me@work.com");
        let ops = ops_at(p.clone(), &server.uri()).await;
        let (client, task) = connect(ops).await;

        // Confirmation gates before network calls.
        let r_tdel = call(
            &client,
            "trash_delete",
            json!({"fs_ids": [42], "yes": false}),
        )
        .await;
        assert_eq!(r_tdel.is_error, Some(true));
        assert_eq!(structured(&r_tdel)["kind"], "ConfirmationRequired");

        let r_tclr = call(&client, "trash_clear", json!({"yes": false})).await;
        assert_eq!(r_tclr.is_error, Some(true));
        assert_eq!(structured(&r_tclr)["kind"], "ConfirmationRequired");

        let r_scancel = call(
            &client,
            "share_cancel",
            json!({"share_ids": [999], "yes": false}),
        )
        .await;
        assert_eq!(r_scancel.is_error, Some(true));
        assert_eq!(structured(&r_scancel)["kind"], "ConfirmationRequired");

        // Roundtrips.
        let tlist = call(&client, "trash_list", json!({"limit": 10})).await;
        assert_ne!(tlist.is_error, Some(true));
        assert_eq!(structured(&tlist)["entries"][0]["fs_id"], 42);

        let trest = call(&client, "trash_restore", json!({"fs_ids": [42]})).await;
        assert_ne!(trest.is_error, Some(true));
        assert_eq!(structured(&trest)["restored"], json!([42]));

        let tdel = call(
            &client,
            "trash_delete",
            json!({"fs_ids": [42], "yes": true}),
        )
        .await;
        assert_ne!(tdel.is_error, Some(true));
        assert_eq!(structured(&tdel)["deleted"], json!([42]));

        let tclr = call(&client, "trash_clear", json!({"yes": true})).await;
        assert_ne!(tclr.is_error, Some(true));
        assert_eq!(structured(&tclr)["task_id"], 3);

        let slist = call(&client, "share_list", json!({"limit": 10, "active": true})).await;
        assert_ne!(slist.is_error, Some(true));
        assert_eq!(structured(&slist)["shares"][0]["share_id"], 999);

        let scancel = call(
            &client,
            "share_cancel",
            json!({"share_ids": [999], "yes": true}),
        )
        .await;
        assert_ne!(scancel.is_error, Some(true));
        assert_eq!(structured(&scancel)["cancelled"], json!([999]));

        shutdown(client, task, &p).await;
    }
}
