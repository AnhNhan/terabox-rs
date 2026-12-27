use super::*;
use crate::config::Config;
use crate::secrets::StoredSession;

impl Ops {
    /// The profile to act as: `--account`, then `TERABOX_ACCOUNT`, then the configured active
    /// profile. Every account command starts here, which is what makes "one active per command,
    /// switchable by name" true in one place instead of in each command.
    pub(super) fn resolve_account(&self, explicit: Option<&str>) -> Result<ActiveAccount> {
        let mut config = Config::load(&self.paths)?;
        // The resolved entry is cloned before the same config is written back: a device id minted
        // into the profile must not have to outlive the borrow it was read under.
        let (name, account) = {
            let (name, account) = config.resolve(explicit)?;
            (name.to_string(), account.clone())
        };
        let (devuid, fresh) = config.account_devuid(&name);
        if fresh {
            // A profile that never gets an authenticated desktop call still keeps the id it was
            // handed, so the first one is also the last one.
            config.save(&self.paths)?;
        }
        // The whole chain, not just the profile's own line: the resolved directory is what every
        // face sees, so a declared per-profile or install-wide default belongs in it before `--to`
        // is compared against anything. Read after the save above, which mints a device id into the
        // same struct.
        let target_dir = config.target_dir_for(Some(&name));
        Ok(ActiveAccount {
            name,
            email: account.email,
            devuid,
            save_password: account.save_password,
            target_dir,
            save_to: account.save_to,
        })
    }

    /// The identity a registered profile signs in as, so the face can skip prompting for an address
    /// it already knows. `None` means no such profile.
    pub fn registered_email(&self, name: &str) -> Option<String> {
        Config::load(&self.paths)
            .ok()?
            .accounts
            .get(name)
            .map(|account| account.email.clone())
    }

    /// The name a login will use, and whether that name is already taken by a different account.
    /// Computed before the network call so a refused `--as` costs the user no login attempt.
    pub(super) fn login_slot(
        &self,
        email: &str,
        as_name: Option<&str>,
        force: bool,
    ) -> Result<String> {
        let config = Config::load(&self.paths)?;
        if let Some(name) = as_name {
            return match config.accounts.get(name) {
                None => Ok(name.to_string()),
                // The same identity under the same name is a refresh, which is how a dead session
                // gets revived; a *different* one is the mistyped `--as` the flag is guarded against.
                Some(existing) if existing.email == email => Ok(name.to_string()),
                Some(_) if force => Ok(name.to_string()),
                Some(existing) => Err(TeraBoxError::ProfileExists(
                    name.to_string(),
                    crate::wire::redact::mask_identity(&existing.email),
                )),
            };
        }
        // No name said: the profile that already holds this identity, or a free derivative of it.
        if let Some(name) = config.find_by_email(email) {
            return Ok(name.to_string());
        }
        Ok(Config::unique_name(
            &config.accounts,
            &crate::config::derived_name(email),
        ))
    }

    /// Sign in, persisting the session when the server hands one over. Returns the profile it
    /// wrote, so the face can name it back to the user.
    ///
    /// The profile is registered *before* the first request: a login that stops at a verification
    /// challenge has to leave a named account behind, which is what the headless-resume contract
    /// (`auth login --code` on a later invocation) depends on.
    pub async fn auth_login(
        &self,
        email: &str,
        as_name: Option<&str>,
        force: bool,
        password: &str,
        save_password: bool,
    ) -> Result<(String, LoginStep)> {
        let name = self.login_slot(email, as_name, force)?;
        self.register(&name, email, save_password, None)?;
        let step = self.session.login(email, password).await?;
        self.persist(email, &step);
        self.finish(&name, email, &step, password, save_password)?;
        Ok((name, step))
    }

    /// Complete a challenge started by an earlier invocation.
    pub async fn auth_resume_code(
        &self,
        account: Option<&str>,
        code: &str,
    ) -> Result<(String, LoginStep)> {
        let account = self.resolve_account(account)?;
        let step = self.session.submit_code(&account.email, code).await?;
        self.persist(&account.email, &step);
        // No password here: a resumed login keeps whatever opt-in the first one recorded.
        self.register(&account.name, &account.email, account.save_password, None)?;
        Ok((account.name, step))
    }

    /// Answer an image captcha; the caller still holds the password.
    pub async fn auth_captcha(
        &self,
        account: Option<&str>,
        password: &str,
        answer: &str,
        save_password: bool,
    ) -> Result<(String, LoginStep)> {
        let account = self.resolve_account(account)?;
        let step = self
            .session
            .answer_captcha(&account.email, password, answer)
            .await?;
        self.persist(&account.email, &step);
        self.finish(
            &account.name,
            &account.email,
            &step,
            password,
            save_password,
        )?;
        Ok((account.name, step))
    }

    /// The password is written only on success, and only under the user's opt-in.
    pub(super) fn finish(
        &self,
        name: &str,
        email: &str,
        step: &LoginStep,
        password: &str,
        save_password: bool,
    ) -> Result<()> {
        let secret = if matches!(step, LoginStep::Authenticated(_)) && save_password {
            Some(password)
        } else {
            None
        };
        self.register(name, email, save_password, secret)
    }

    /// Write the profile into the registry and point the install at it, so the account just signed
    /// in is the one the next command acts as. `--save-password` stays a discrete, deletable thing.
    pub(super) fn register(
        &self,
        name: &str,
        email: &str,
        save_password: bool,
        password: Option<&str>,
    ) -> Result<()> {
        let mut config = Config::load(&self.paths)?;
        config.upsert(name, email).save_password = save_password;
        config.set_active(name);
        config.save(&self.paths)?;
        // A name moved onto a different identity is not a refresh of the account that held it, and
        // the store must not inherit its pictures: inside the no-ask tier that would serve one
        // account's drive to another, silently, through the flag `--force` documents. `auth login
        // --as NAME --force` arrives here, so the debt is paid once. A same-identity refresh keeps
        // its listings — that is what a refresh is for, and dropping them would make the cache
        // useless on the common path.
        self.cache.forget_identity(name, email);
        if let Some(secret) = password {
            self.session.store(email).save_password(email, secret)?;
        }
        Ok(())
    }

    /// Every registered profile, answered from the registry and the secret store alone. Listing the
    /// accounts has to work with the network down and must not spend a quota call per profile.
    pub fn auth_list(&self) -> Result<Vec<ProfileInfo>> {
        let config = Config::load(&self.paths)?;
        Ok(config
            .accounts
            .iter()
            .map(|(name, account)| {
                let store = self.session.store(&account.email);
                let secret_store = store.label();
                let session = store
                    .load_session(&account.email)
                    .ok()
                    .flatten()
                    .map(|session| session.saved_at);
                ProfileInfo {
                    profile: name.clone(),
                    email: account.email.clone(),
                    username: account.username.clone(),
                    active: config.active.as_deref() == Some(name.as_str()),
                    signed_in: session.is_some(),
                    signed_in_at: session,
                    secret_store,
                    save_password: account.save_password,
                }
            })
            .collect())
    }

    /// Point the install at a registered profile.
    pub fn auth_switch(&self, name: &str) -> Result<String> {
        let mut config = Config::load(&self.paths)?;
        if !config.accounts.contains_key(name) {
            return Err(TeraBoxError::NoSuchAccount(name.to_string()));
        }
        config.set_active(name);
        config.save(&self.paths)?;
        Ok(name.to_string())
    }

    /// Forget profiles and delete the secrets they hold. The active pointer is cleared rather than
    /// moved to a neighbour when it named one of them: running the next command as an account nobody
    /// chose is the thing this contract promised not to do.
    ///
    /// Returns the names removed, so the face can report exactly which accounts it destroyed.
    pub fn auth_logout(&self, name: Option<&str>, all: bool) -> Result<Vec<String>> {
        let mut config = Config::load(&self.paths)?;
        let targets: Vec<String> = if all {
            config.accounts.keys().cloned().collect()
        } else {
            vec![config.resolve(name)?.0.to_string()]
        };
        let mut removed = Vec::new();
        for name in &targets {
            let Some(account) = config.remove(name) else {
                continue;
            };
            let store = self.session.store(&account.email);
            store.delete(&account.email)?;
            // Forgetting an account forgets its picture of the drive too: a listing is a copy of
            // someone's private tree, and keeping it after the user said forget this account would
            // leave the store holding what the registry no longer admits to.
            self.cache.clear(Some(name));
            removed.push(name.to_string());
        }
        config.save(&self.paths)?;
        Ok(removed)
    }

    /// Ask every profile what it reports, one after another. One unusable session must not hide the
    /// others, so each row carries its own answer instead of the run carrying one.
    pub async fn auth_status_all(&self) -> Result<Vec<ProfileStatus>> {
        let config = Config::load(&self.paths)?;
        let mut rows = Vec::new();
        for (name, account) in &config.accounts {
            rows.push(self.profile_status(name, account, &config).await);
        }
        Ok(rows)
    }

    /// One profile's answer to `auth status --all`, including the refusal when it has no session or
    /// the server rejected it. Errors are recorded, never raised: the row for a live account is
    /// worth nothing if a dead one ends the command.
    pub(super) async fn profile_status(
        &self,
        name: &str,
        account: &crate::config::Account,
        config: &Config,
    ) -> ProfileStatus {
        let store = self.session.store(&account.email);
        let secret_store = store.label();
        let base = ProfileStatus {
            profile: name.to_string(),
            email: account.email.clone(),
            username: None,
            active: config.active.as_deref() == Some(name),
            valid: false,
            error: None,
            tier: None,
            quota_used: None,
            quota_total: None,
            signed_in_at: None,
            secret_store,
        };
        let session = match store.load_session(&account.email) {
            Ok(Some(session)) => session,
            // The row names whatever the store or the server actually said, rather than a guess
            // invented here: a reader of `--all` is deciding which account to fix.
            Ok(None) => {
                return ProfileStatus {
                    error: Some(TeraBoxError::AuthRequired.kind().to_string()),
                    ..base
                };
            }
            Err(e) => {
                return ProfileStatus {
                    error: Some(e.kind().to_string()),
                    ..base
                };
            }
        };
        let base = ProfileStatus {
            signed_in_at: Some(session.saved_at),
            ..base
        };
        self.wire().replace_cookies(&session.cookies);
        *self.active_identity.lock().expect("active identity") = Some(account.email.clone());
        let (quota_used, quota_total) = match self.quota_report().await {
            Ok(quota) => quota,
            Err(e) => {
                return ProfileStatus {
                    error: Some(e.kind().to_string()),
                    ..base
                };
            }
        };
        let username = self.username().await;
        if let Some(u) = &username {
            self.remember_username(name, u);
        }
        ProfileStatus {
            valid: true,
            username,
            tier: Some(self.tier().await),
            quota_used,
            quota_total,
            ..base
        }
    }

    /// Persist a session when the server handed one over. A failed write is reported by the caller
    /// re-running login, not by losing an authenticated session that was already earned.
    pub(super) fn persist(&self, email: &str, step: &LoginStep) {
        if let LoginStep::Authenticated(session) = step {
            let store = self.session.store(email);
            if let Err(e) = store.save_session(session) {
                tracing::warn!(%e, "could not persist session");
            }
        }
    }

    /// Where this account's secrets actually live, so status can say which backend is in use.
    pub fn store_label(&self, email: &str) -> &'static str {
        self.session.store(email).label()
    }

    /// A challenge left by an earlier invocation — non-TTY callers read this instead of prompting.
    /// The profile it belongs to comes back with it: a headless resume has to be typeable, and the
    /// account is named now rather than assumed from whichever address the config last held.
    pub async fn auth_pending(
        &self,
        account: Option<&str>,
    ) -> Result<(String, Option<crate::session::challenge::PendingChallenge>)> {
        let account = self.resolve_account(account)?;
        let pending = self.session.pending(&account.email)?;
        Ok((account.name, pending))
    }

    /// Load the stored session and replace the wire jar's cookies with it. Every authenticated
    /// drive operation goes through here: checking that a session exists is not the same as using
    /// it, and clearing stale cookies stops another account's cookies from bleeding across calls.
    pub(super) fn use_session(&self, email: &str) -> Result<StoredSession> {
        let session = self
            .session
            .store(email)
            .load_session(email)?
            .ok_or(TeraBoxError::AuthRequired)?;
        self.wire().replace_cookies(&session.cookies);
        *self.active_identity.lock().expect("active identity") = Some(email.to_string());
        Ok(session)
    }

    /// Load the stored session and merge its cookies into the jar (preserving `browserid` and
    /// any `BDCLND` unlock ticket from an anonymous share check immediately before this call).
    pub(super) fn merge_session(&self, email: &str) -> Result<StoredSession> {
        let session = self
            .session
            .store(email)
            .load_session(email)?
            .ok_or(TeraBoxError::AuthRequired)?;
        self.wire().seed(&session.cookies);
        *self.active_identity.lock().expect("active identity") = Some(email.to_string());
        Ok(session)
    }

    /// What `auth status` prints: identity, tier, quota, session validity.
    pub async fn auth_status(&self, account: Option<&str>) -> Result<AccountStatus> {
        let account = self.resolve_account(account)?;
        let session = self.use_session(&account.email)?;
        let (quota_used, quota_total) = self.quota_report().await?;
        let username = self.username().await;
        if let Some(u) = &username {
            self.remember_username(&account.name, u);
        }
        Ok(AccountStatus {
            username,
            tier: self.tier().await,
            quota_used,
            quota_total,
            secret_store: self.session.store(&account.email).label(),
            profile: account.name,
            email: account.email,
            signed_in_at: session.saved_at,
        })
    }

    /// Quota for the session already on the wire. Shared by `auth status` and `auth status --all`
    /// so the two cannot disagree about what a quota answer means.
    pub(super) async fn quota_report(&self) -> Result<(Option<u64>, Option<u64>)> {
        let value = self
            .wire()
            .get_json(
                self.wire().endpoints.quota(),
                &self.wire().endpoints.web_query(),
            )
            .await?;
        Ok((
            quota_number(&value, &["used", "used_size"]),
            quota_number(&value, &["total", "size"]),
        ))
    }

    /// Product tier, from the membership service. A failure here must not sink `auth status`: the
    /// identity and quota already fetched stay truthful, so an unreadable tier reports as unknown.
    pub(super) async fn tier(&self) -> String {
        let mut query = self.wire().endpoints.web_query();
        query.push(("method", "query".to_string()));
        let Ok(value) = self
            .wire()
            .get_json(self.wire().endpoints.membership(), &query)
            .await
        else {
            return "unknown".to_string();
        };
        // Only answer when the membership payload is actually present: an error body would leave
        // `is_vip` absent, and reading that as "free" would be a false answer on a failed call.
        let Some(member) = value.get("data").and_then(|d| d.get("member_info")) else {
            return "unknown".to_string();
        };
        let flag = |name: &str| {
            member
                .get(name)
                .map(|v| v.as_i64().is_some_and(|n| n > 0) || v.as_bool().unwrap_or(false))
                .unwrap_or(false)
        };
        if flag("is_vip") || flag("vip_type") {
            "premium".to_string()
        } else {
            "free".to_string()
        }
    }

    /// Account name reported by TeraBox (e.g. `USER[hex-id]` or a chosen display name), best effort.
    /// A failure here must not sink `auth status`.
    pub(super) async fn username(&self) -> Option<String> {
        let pick_name = |obj: &serde_json::Value| -> Option<String> {
            for key in ["nick_name", "display_name", "uname", "username"] {
                if let Some(s) = obj.get(key).and_then(|v| v.as_str()) {
                    let trimmed = s.trim();
                    if !trimmed.is_empty() {
                        return Some(trimmed.to_string());
                    }
                }
            }
            None
        };

        let check = self
            .wire()
            .get_json(
                self.wire().endpoints.check_login(),
                &self.wire().endpoints.web_query(),
            )
            .await
            .ok()?;
        if let Some(name) = pick_name(&check) {
            return Some(name);
        }
        let uk = check.get("uk").and_then(|v| {
            v.as_u64()
                .map(|n| n.to_string())
                .or_else(|| v.as_i64().filter(|&n| n > 0).map(|n| n.to_string()))
                .or_else(|| {
                    v.as_str()
                        .map(str::trim)
                        .filter(|s| !s.is_empty() && *s != "0")
                        .map(str::to_string)
                })
        })?;
        let mut query = self.wire().endpoints.web_query();
        query.push(("user_list", format!("[{uk}]")));
        query.push(("need_relation", "0".to_string()));
        query.push(("need_secret_info", "0".to_string()));
        let info = self
            .wire()
            .get_json(self.wire().endpoints.user_getinfo(), &query)
            .await
            .ok()?;
        info.pointer("/records/0").and_then(pick_name)
    }

    /// Cache the server-reported account name in config so offline listings (`auth list`) can show it.
    pub(super) fn remember_username(&self, profile: &str, username: &str) {
        let Ok(mut config) = Config::load(&self.paths) else {
            return;
        };
        if let Some(account) = config.accounts.get_mut(profile)
            && account.username.as_deref() != Some(username)
        {
            account.username = Some(username.to_string());
            let _ = config.save(&self.paths);
        }
    }
}
