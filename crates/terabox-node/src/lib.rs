//! Node.js (Node-API / napi-rs) bindings for `terabox-core`.
//!
//! Exposes [`NativeClient`] and [`CancelToken`] for the JS wrapper in `index.js`, which adds
//! typed `TeraBoxError` instances (`err.code = TeraBoxError::kind()`) and `AbortSignal` bridging.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use napi::bindgen_prelude::*;
use napi::threadsafe_function::{ErrorStrategy, ThreadsafeFunction, ThreadsafeFunctionCallMode};
use napi_derive::napi;
use serde::Serialize;
use serde_json::{Value, json};
use terabox_core::config::Paths;
use terabox_core::error::TeraBoxError;
use terabox_core::ops::{
    DEFAULT_CONCURRENCY, Fetch, LoginStep, Ops, Put, SearchQuery, ShareCreate,
};
use terabox_core::progress::{self, Event, Reporter};
use tokio_util::sync::CancellationToken;

/// Prefix embedded in native error messages so `index.js` can reconstruct a typed `TeraBoxError`
/// with `.code = TeraBoxError::kind()` without losing the original error text.
const ERR_PREFIX: &str = "TERABOX_ERROR::";

fn to_napi_err(err: TeraBoxError) -> Error {
    Error::from_reason(format!("{ERR_PREFIX}{}::{err}", err.kind()))
}

fn to_json<T: Serialize>(value: &T) -> Result<Value> {
    serde_json::to_value(value).map_err(|e| Error::from_reason(format!("serialize failed: {e}")))
}

fn login_step_json(account: String, step: LoginStep) -> Value {
    match step {
        LoginStep::Authenticated(session) => json!({
            "status": "authenticated",
            "account": account,
            "email": session.email,
        }),
        LoginStep::NeedsCode { expires_at } => json!({
            "status": "needs_code",
            "account": account,
            "expires_at": expires_at,
        }),
        LoginStep::NeedsCaptcha { image, saved_to } => json!({
            "status": "needs_captcha",
            "account": account,
            "saved_to": saved_to,
            "image_base64": base64::engine::general_purpose::STANDARD.encode(image),
        }),
    }
}

fn parse_u64_ids(ids: &[String], label: &str) -> Result<Vec<u64>> {
    ids.iter()
        .map(|s| {
            s.trim()
                .parse::<u64>()
                .map_err(|_| Error::from_reason(format!("invalid {label}: {s}")))
        })
        .collect()
}

fn make_reporter(on_progress: Option<ThreadsafeFunction<Value, ErrorStrategy::Fatal>>) -> Reporter {
    match on_progress {
        Some(tsfn) => Arc::new(move |event: Event| {
            if let Ok(val) = serde_json::to_value(&event) {
                let _ = tsfn.call(val, ThreadsafeFunctionCallMode::NonBlocking);
            }
        }),
        None => progress::silent(),
    }
}

fn resolve_paths(
    config_dir: Option<String>,
    state_dir: Option<String>,
    no_keyring: bool,
) -> Result<Paths> {
    let mut paths = Paths::resolve().map_err(to_napi_err)?;
    if let Some(dir) = config_dir {
        let dir = PathBuf::from(dir);
        paths.session_file = dir.join("session.json");
        paths.config_file = dir.join("config.toml");
        paths.defaults_file = dir.join("defaults.toml");
        paths.config_dir = dir;
    }
    if let Some(dir) = state_dir {
        let dir = PathBuf::from(dir);
        paths.challenges_dir = dir.join("challenges");
        paths.state_dir = dir;
    }
    paths.no_keyring = no_keyring;
    Ok(paths)
}

#[napi(object)]
#[derive(Default)]
pub struct CreateOptions {
    pub config_dir: Option<String>,
    pub state_dir: Option<String>,
    pub wire_dump: Option<String>,
    pub no_keyring: Option<bool>,
}

#[napi(object)]
#[derive(Default)]
pub struct AccountOptions {
    pub account: Option<String>,
}

#[napi(object)]
#[derive(Default)]
pub struct LogoutOptions {
    pub account: Option<String>,
    pub all: Option<bool>,
}

#[napi(object)]
#[derive(Default)]
pub struct LoginOptions {
    pub as_name: Option<String>,
    pub force: Option<bool>,
    pub save_password: Option<bool>,
}

#[napi(object)]
#[derive(Default)]
pub struct CaptchaOptions {
    pub account: Option<String>,
    pub save_password: Option<bool>,
}

#[napi(object)]
#[derive(Default)]
pub struct LsOptions {
    pub account: Option<String>,
    pub limit: Option<u32>,
    pub live: Option<bool>,
}

#[napi(object)]
#[derive(Default)]
pub struct SearchOptions {
    pub account: Option<String>,
    pub dir: Option<String>,
    pub no_recursion: Option<bool>,
    pub folders_only: Option<bool>,
    pub limit: Option<u32>,
    pub live: Option<bool>,
}

#[napi(object)]
#[derive(Default)]
pub struct LinkOptions {
    pub password: Option<String>,
    pub per_dir: Option<u32>,
    pub depth: Option<u32>,
    pub max_requests: Option<u32>,
}

#[napi(object)]
#[derive(Default)]
pub struct GetOptions {
    pub account: Option<String>,
    pub to: Option<String>,
    pub password: Option<String>,
    pub force: Option<bool>,
    pub recursive: Option<bool>,
    pub allow_root: Option<bool>,
    pub depth: Option<u32>,
    pub concurrency: Option<u32>,
    pub pre_count: Option<bool>,
    pub spans: Option<u32>,
    pub save_to: Option<String>,
    pub keep_copy: Option<bool>,
    pub no_solve_captcha: Option<bool>,
    pub dry_run: Option<bool>,
}

#[napi(object)]
#[derive(Default)]
pub struct PutOptions {
    pub account: Option<String>,
    pub force: Option<bool>,
    pub recursive: Option<bool>,
    pub concurrency: Option<u32>,
    pub dry_run: Option<bool>,
}

#[napi(object)]
#[derive(Default)]
pub struct ShareCreateOptions {
    pub account: Option<String>,
    pub period: Option<u32>,
    pub password: Option<String>,
}

#[napi(object)]
#[derive(Default)]
pub struct ShareSaveOptions {
    pub account: Option<String>,
    pub password: Option<String>,
    pub no_solve_captcha: Option<bool>,
}

#[napi(object)]
#[derive(Default)]
pub struct ListLimitOptions {
    pub account: Option<String>,
    pub limit: Option<u32>,
}

#[napi(object)]
#[derive(Default)]
pub struct DupesOptions {
    pub account: Option<String>,
    pub recursive: Option<bool>,
}

#[napi(object)]
#[derive(Default)]
pub struct TransfersCleanOptions {
    pub force: Option<bool>,
    pub dry_run: Option<bool>,
}

/// Cooperative cancellation handle for long-running transfers (`get`, `put`, `du`, `dupes`).
#[napi]
#[derive(Clone)]
pub struct CancelToken {
    inner: CancellationToken,
}

#[napi]
impl CancelToken {
    #[napi(constructor)]
    #[allow(clippy::new_without_default)]
    pub fn new() -> Self {
        Self {
            inner: CancellationToken::new(),
        }
    }

    #[napi]
    pub fn cancel(&self) {
        self.inner.cancel();
    }

    #[napi]
    pub fn is_cancelled(&self) -> bool {
        self.inner.is_cancelled()
    }
}

/// Native in-process TeraBox client backed by `terabox-core::Ops`.
#[napi]
pub struct NativeClient {
    ops: Arc<Ops>,
}

#[napi]
impl NativeClient {
    #[napi]
    pub async fn create(options: Option<CreateOptions>) -> Result<Self> {
        let opts = options.unwrap_or_default();
        let paths = resolve_paths(
            opts.config_dir,
            opts.state_dir,
            opts.no_keyring.unwrap_or(false),
        )?;
        let dump = opts.wire_dump.map(PathBuf::from);
        let ops = Ops::new(paths, dump.as_deref())
            .await
            .map_err(to_napi_err)?;
        Ok(Self { ops: Arc::new(ops) })
    }

    #[napi]
    pub async fn auth_login(
        &self,
        email: String,
        password: String,
        options: Option<LoginOptions>,
    ) -> Result<Value> {
        let opts = options.unwrap_or_default();
        let (account, step) = self
            .ops
            .auth_login(
                &email,
                opts.as_name.as_deref(),
                opts.force.unwrap_or(false),
                &password,
                opts.save_password.unwrap_or(false),
            )
            .await
            .map_err(to_napi_err)?;
        Ok(login_step_json(account, step))
    }

    #[napi]
    pub async fn auth_resume_code(
        &self,
        code: String,
        options: Option<AccountOptions>,
    ) -> Result<Value> {
        let account = options.and_then(|o| o.account);
        let (name, step) = self
            .ops
            .auth_resume_code(account.as_deref(), &code)
            .await
            .map_err(to_napi_err)?;
        Ok(login_step_json(name, step))
    }

    #[napi]
    pub async fn auth_captcha(
        &self,
        password: String,
        answer: String,
        options: Option<CaptchaOptions>,
    ) -> Result<Value> {
        let opts = options.unwrap_or_default();
        let (name, step) = self
            .ops
            .auth_captcha(
                opts.account.as_deref(),
                &password,
                &answer,
                opts.save_password.unwrap_or(false),
            )
            .await
            .map_err(to_napi_err)?;
        Ok(login_step_json(name, step))
    }

    #[napi]
    pub async fn auth_pending(&self, options: Option<AccountOptions>) -> Result<Value> {
        let account = options.and_then(|o| o.account);
        let (name, pending) = self
            .ops
            .auth_pending(account.as_deref())
            .await
            .map_err(to_napi_err)?;
        Ok(json!({
            "account": name,
            "pending": pending,
        }))
    }

    #[napi]
    pub async fn auth_status(&self, options: Option<AccountOptions>) -> Result<Value> {
        let account = options.and_then(|o| o.account);
        let status = self
            .ops
            .auth_status(account.as_deref())
            .await
            .map_err(to_napi_err)?;
        to_json(&status)
    }

    #[napi]
    pub fn auth_list(&self) -> Result<Value> {
        let list = self.ops.auth_list().map_err(to_napi_err)?;
        to_json(&list)
    }

    #[napi]
    pub fn auth_switch(&self, name: String) -> Result<String> {
        self.ops.auth_switch(&name).map_err(to_napi_err)
    }

    #[napi]
    pub fn auth_logout(&self, options: Option<LogoutOptions>) -> Result<Vec<String>> {
        let opts = options.unwrap_or_default();
        self.ops
            .auth_logout(opts.account.as_deref(), opts.all.unwrap_or(false))
            .map_err(to_napi_err)
    }

    #[napi]
    pub async fn ls(&self, path: Option<String>, options: Option<LsOptions>) -> Result<Value> {
        let opts = options.unwrap_or_default();
        let dir = path.unwrap_or_else(|| "/".to_string());
        let read = self
            .ops
            .read_listing(
                opts.account.as_deref(),
                &dir,
                opts.limit.unwrap_or(0),
                opts.live.unwrap_or(false),
            )
            .await
            .map_err(to_napi_err)?;
        to_json(&read)
    }

    #[napi]
    pub async fn search(&self, key: String, options: Option<SearchOptions>) -> Result<Value> {
        let opts = options.unwrap_or_default();
        let ask = SearchQuery {
            key,
            dir: opts.dir.unwrap_or_else(|| "/".to_string()),
            recursive: !opts.no_recursion.unwrap_or(false),
            folders_only: opts.folders_only.unwrap_or(false),
            limit: opts.limit.unwrap_or(0),
        };
        let silent = progress::silent();
        let read = self
            .ops
            .read_search(
                opts.account.as_deref(),
                &ask,
                opts.live.unwrap_or(false),
                &silent,
            )
            .await
            .map_err(to_napi_err)?;
        to_json(&read)
    }

    #[napi]
    pub async fn link(&self, link: String, options: Option<LinkOptions>) -> Result<Value> {
        let opts = options.unwrap_or_default();
        let info = self
            .ops
            .share_ls_with_password(
                &link,
                opts.password.as_deref(),
                opts.per_dir.unwrap_or(0),
                opts.depth.unwrap_or(0),
                opts.max_requests.unwrap_or(0),
            )
            .await
            .map_err(to_napi_err)?;
        to_json(&info)
    }

    #[napi]
    pub async fn get(
        &self,
        source: String,
        options: Option<GetOptions>,
        on_progress: Option<ThreadsafeFunction<Value, ErrorStrategy::Fatal>>,
        cancel: Option<&CancelToken>,
    ) -> Result<Value> {
        let opts = options.unwrap_or_default();
        let cancel_tok = cancel.map(|c| c.inner.clone()).unwrap_or_default();
        let concurrency = match opts.concurrency {
            Some(n) => (n as usize).max(1),
            None => self.ops.default_concurrency(opts.account.as_deref()).await,
        };
        let fetch = Fetch {
            to: opts.to.map(PathBuf::from),
            force: opts.force.unwrap_or(false),
            recursive: opts.recursive.unwrap_or(false),
            allow_root: opts.allow_root.unwrap_or(false),
            depth: opts.depth.map(|d| d as usize),
            concurrency,
            pre_count: opts.pre_count.unwrap_or(false),
            spans: opts.spans.map(|s| s as usize).unwrap_or(1),
            save_to: opts.save_to,
            keep_copy: opts.keep_copy.unwrap_or(false),
            solve_captcha: !opts.no_solve_captcha.unwrap_or(false),
            invoker_handover: false,
        };
        if opts.dry_run.unwrap_or(false) {
            let plan = self
                .ops
                .plan_get(
                    opts.account.as_deref(),
                    &source,
                    opts.password.as_deref(),
                    &fetch,
                    &cancel_tok,
                )
                .await
                .map_err(to_napi_err)?;
            return to_json(&plan);
        }
        let reporter = make_reporter(on_progress);
        let report = if source.starts_with("http://") || source.starts_with("https://") {
            self.ops
                .get_share_with_password(
                    opts.account.as_deref(),
                    &source,
                    opts.password.as_deref(),
                    &fetch,
                    &reporter,
                    &cancel_tok,
                )
                .await
                .map_err(to_napi_err)?
        } else {
            self.ops
                .get_with_progress(
                    opts.account.as_deref(),
                    &source,
                    &fetch,
                    &reporter,
                    &cancel_tok,
                )
                .await
                .map_err(to_napi_err)?
        };
        to_json(&report)
    }

    #[napi]
    pub async fn put(
        &self,
        sources: Vec<String>,
        to: String,
        options: Option<PutOptions>,
        on_progress: Option<ThreadsafeFunction<Value, ErrorStrategy::Fatal>>,
        cancel: Option<&CancelToken>,
    ) -> Result<Value> {
        let opts = options.unwrap_or_default();
        let cancel_tok = cancel.map(|c| c.inner.clone()).unwrap_or_default();
        let concurrency = match opts.concurrency {
            Some(n) => (n as usize).max(1),
            None => self
                .ops
                .default_concurrency(opts.account.as_deref())
                .await
                .max(DEFAULT_CONCURRENCY.min(1)),
        };
        let put = Put {
            to: Some(to),
            force: opts.force.unwrap_or(false),
            recursive: opts.recursive.unwrap_or(false),
            concurrency,
        };
        let paths: Vec<PathBuf> = sources.into_iter().map(PathBuf::from).collect();
        if opts.dry_run.unwrap_or(false) {
            let plan = self
                .ops
                .plan_put(opts.account.as_deref(), &paths, &put, &cancel_tok)
                .await
                .map_err(to_napi_err)?;
            return to_json(&plan);
        }
        let reporter = make_reporter(on_progress);
        let report = self
            .ops
            .put_with_progress(
                opts.account.as_deref(),
                &paths,
                &put,
                &reporter,
                &cancel_tok,
            )
            .await
            .map_err(to_napi_err)?;
        to_json(&report)
    }

    #[napi]
    pub async fn mkdir(&self, path: String, options: Option<AccountOptions>) -> Result<Value> {
        let account = options.and_then(|o| o.account);
        let report = self
            .ops
            .mkdir(account.as_deref(), &path)
            .await
            .map_err(to_napi_err)?;
        to_json(&report)
    }

    #[napi]
    pub async fn rename(
        &self,
        path: String,
        newname: String,
        options: Option<AccountOptions>,
    ) -> Result<Value> {
        let account = options.and_then(|o| o.account);
        let report = self
            .ops
            .rename(account.as_deref(), &path, &newname)
            .await
            .map_err(to_napi_err)?;
        to_json(&report)
    }

    #[napi]
    pub async fn mv(
        &self,
        paths: Vec<String>,
        dest: String,
        options: Option<AccountOptions>,
    ) -> Result<Value> {
        let account = options.and_then(|o| o.account);
        let report = self
            .ops
            .r#move(account.as_deref(), &paths, &dest)
            .await
            .map_err(to_napi_err)?;
        to_json(&report)
    }

    #[napi]
    pub async fn cp(
        &self,
        paths: Vec<String>,
        dest: String,
        options: Option<AccountOptions>,
    ) -> Result<Value> {
        let account = options.and_then(|o| o.account);
        let report = self
            .ops
            .copy(account.as_deref(), &paths, &dest)
            .await
            .map_err(to_napi_err)?;
        to_json(&report)
    }

    #[napi]
    pub async fn del(&self, paths: Vec<String>, options: Option<AccountOptions>) -> Result<Value> {
        let account = options.and_then(|o| o.account);
        let report = self
            .ops
            .delete(account.as_deref(), &paths)
            .await
            .map_err(to_napi_err)?;
        to_json(&report)
    }

    #[napi]
    pub async fn share_create(
        &self,
        paths: Vec<String>,
        options: Option<ShareCreateOptions>,
    ) -> Result<Value> {
        let opts = options.unwrap_or_default();
        let create = ShareCreate {
            period: opts.period.unwrap_or(0),
            password: opts.password,
        };
        let created = self
            .ops
            .share_create(opts.account.as_deref(), &paths, &create)
            .await
            .map_err(to_napi_err)?;
        to_json(&created)
    }

    #[napi]
    pub async fn share_save(
        &self,
        link: String,
        to: Option<String>,
        options: Option<ShareSaveOptions>,
        cancel: Option<&CancelToken>,
    ) -> Result<Value> {
        let opts = options.unwrap_or_default();
        let cancel_tok = cancel.map(|c| c.inner.clone()).unwrap_or_default();
        let silent = progress::silent();
        let report = self
            .ops
            .share_save_to_drive(
                opts.account.as_deref(),
                &link,
                opts.password.as_deref(),
                to.as_deref(),
                !opts.no_solve_captcha.unwrap_or(false),
                &silent,
                &cancel_tok,
            )
            .await
            .map_err(to_napi_err)?;
        to_json(&report)
    }

    #[napi]
    pub async fn share_list(&self, options: Option<ListLimitOptions>) -> Result<Value> {
        let opts = options.unwrap_or_default();
        let report = self
            .ops
            .share_list(opts.account.as_deref(), opts.limit.unwrap_or(0))
            .await
            .map_err(to_napi_err)?;
        to_json(&report)
    }

    #[napi]
    pub async fn share_cancel(
        &self,
        share_ids: Vec<String>,
        options: Option<AccountOptions>,
    ) -> Result<Value> {
        let ids = parse_u64_ids(&share_ids, "share id")?;
        let account = options.and_then(|o| o.account);
        let report = self
            .ops
            .share_cancel(account.as_deref(), &ids)
            .await
            .map_err(to_napi_err)?;
        to_json(&report)
    }

    #[napi]
    pub async fn trash_list(&self, options: Option<ListLimitOptions>) -> Result<Value> {
        let opts = options.unwrap_or_default();
        let entries = self
            .ops
            .trash_list(opts.account.as_deref(), opts.limit.unwrap_or(0))
            .await
            .map_err(to_napi_err)?;
        to_json(&entries)
    }

    #[napi]
    pub async fn trash_restore(
        &self,
        fs_ids: Vec<String>,
        options: Option<AccountOptions>,
    ) -> Result<Value> {
        let ids = parse_u64_ids(&fs_ids, "fs_id")?;
        let account = options.and_then(|o| o.account);
        let report = self
            .ops
            .trash_restore(account.as_deref(), &ids)
            .await
            .map_err(to_napi_err)?;
        to_json(&report)
    }

    #[napi]
    pub async fn trash_delete(
        &self,
        fs_ids: Vec<String>,
        options: Option<AccountOptions>,
    ) -> Result<Value> {
        let ids = parse_u64_ids(&fs_ids, "fs_id")?;
        let account = options.and_then(|o| o.account);
        let report = self
            .ops
            .trash_delete(account.as_deref(), &ids)
            .await
            .map_err(to_napi_err)?;
        to_json(&report)
    }

    #[napi]
    pub async fn trash_clear(&self, options: Option<AccountOptions>) -> Result<Value> {
        let account = options.and_then(|o| o.account);
        let report = self
            .ops
            .trash_clear(account.as_deref())
            .await
            .map_err(to_napi_err)?;
        to_json(&report)
    }

    #[napi]
    pub async fn du(
        &self,
        path: Option<String>,
        options: Option<AccountOptions>,
        cancel: Option<&CancelToken>,
    ) -> Result<Value> {
        let account = options.and_then(|o| o.account);
        let dir = path.unwrap_or_else(|| "/".to_string());
        let cancel_tok = cancel.map(|c| c.inner.clone()).unwrap_or_default();
        let count = self
            .ops
            .count_folder(account.as_deref(), &dir, &cancel_tok)
            .await
            .map_err(to_napi_err)?;
        to_json(&count)
    }

    #[napi]
    pub async fn dupes(
        &self,
        path: Option<String>,
        options: Option<DupesOptions>,
        cancel: Option<&CancelToken>,
    ) -> Result<Value> {
        let opts = options.unwrap_or_default();
        let dir = path.unwrap_or_else(|| "/".to_string());
        let cancel_tok = cancel.map(|c| c.inner.clone()).unwrap_or_default();
        let report = self
            .ops
            .scan_dupes(
                opts.account.as_deref(),
                &dir,
                opts.recursive.unwrap_or(true),
                &cancel_tok,
            )
            .await
            .map_err(to_napi_err)?;
        to_json(&report)
    }

    #[napi]
    pub fn transfers_list(&self) -> Result<Value> {
        let jobs = self.ops.transfers();
        to_json(&jobs)
    }

    #[napi]
    pub fn transfers_clean(
        &self,
        older_than_secs: f64,
        options: Option<TransfersCleanOptions>,
    ) -> Result<Value> {
        if !older_than_secs.is_finite() || older_than_secs < 0.0 {
            return Err(Error::from_reason(
                "olderThanSecs must be a non-negative finite number",
            ));
        }
        let opts = options.unwrap_or_default();
        let plan = self.ops.transfers_prune_plan(
            Duration::from_secs_f64(older_than_secs),
            opts.force.unwrap_or(false),
        );
        if !opts.dry_run.unwrap_or(false) && !plan.removed.is_empty() {
            let keys: Vec<String> = plan.removed.iter().map(|job| job.key.clone()).collect();
            self.ops.transfers_prune(&keys).map_err(to_napi_err)?;
        }
        to_json(&plan)
    }

    #[napi]
    pub fn cache_clear(&self, options: Option<AccountOptions>) -> Result<Value> {
        let account = options.and_then(|o| o.account);
        let cleared = self
            .ops
            .cache_clear(account.as_deref())
            .map_err(to_napi_err)?;
        to_json(&cleared)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_encoding_carries_kind_and_message() {
        let err = to_napi_err(TeraBoxError::TargetExists("/a/b.txt".to_string()));
        assert_eq!(
            err.reason,
            "TERABOX_ERROR::TargetExists::/a/b.txt already exists in the drive"
        );
    }

    #[test]
    fn u64_id_parser_handles_large_ids_and_rejects_garbage() {
        let ids = parse_u64_ids(
            &["18446744073709551615".to_string(), " 42 ".to_string()],
            "fs_id",
        )
        .expect("valid u64s");
        assert_eq!(ids, vec![u64::MAX, 42]);
        assert!(parse_u64_ids(&["not-a-number".to_string()], "fs_id").is_err());
    }

    #[test]
    fn resolve_paths_applies_config_and_state_overrides() {
        let p = resolve_paths(
            Some("/tmp/tb-cfg".to_string()),
            Some("/tmp/tb-state".to_string()),
            true,
        )
        .expect("resolve");
        assert_eq!(p.config_dir, PathBuf::from("/tmp/tb-cfg"));
        assert_eq!(p.config_file, PathBuf::from("/tmp/tb-cfg/config.toml"));
        assert_eq!(p.state_dir, PathBuf::from("/tmp/tb-state"));
        assert_eq!(p.challenges_dir, PathBuf::from("/tmp/tb-state/challenges"));
        assert!(p.no_keyring);
        assert!(p.keyring_disabled());
    }
}
