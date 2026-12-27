//! On-disk configuration and the fixed paths every other layer reads.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{Result, TeraBoxError};

#[derive(Debug, Clone)]
pub struct Paths {
    pub config_dir: PathBuf,
    pub state_dir: PathBuf,
    pub challenges_dir: PathBuf,
    pub session_file: PathBuf,
    pub config_file: PathBuf,
    /// The per-user declarative layer, below the config this app writes. A file the installer owns
    /// and the app never writes — which is the only reason a second name next to `config.toml`
    /// exists at all: `Config::save` rewrites `config.toml` whole, so a managed file cannot be it.
    pub defaults_file: PathBuf,
    /// The per-machine declarative layer: `/etc/terabox/config.toml`, or `PROGRAMDATA` on Windows.
    /// Kept as a field rather than derived so a test can point it somewhere that is not `/etc`.
    pub system_config_file: PathBuf,
    /// When true, bypasses OS keyring probing and forces the `0600` file backend without
    /// mutating `TERABOX_NO_KEYRING` in the process environment.
    pub no_keyring: bool,
}

impl Paths {
    /// True when keyring access is disabled either per-instance (`no_keyring`) or via
    /// `TERABOX_NO_KEYRING`.
    pub fn keyring_disabled(&self) -> bool {
        self.no_keyring || std::env::var_os("TERABOX_NO_KEYRING").is_some()
    }

    /// XDG-style locations, resolved once. `dirs` falls back to `~/.config` and `~/.local/state`.
    pub fn resolve() -> Result<Self> {
        let config_dir = dirs::config_dir()
            .map(|d| d.join("terabox"))
            .ok_or_else(|| TeraBoxError::Storage("no config directory".to_string()))?;
        let state_dir = dirs::state_dir()
            .map(|d| d.join("terabox"))
            .unwrap_or_else(|| config_dir.join("state"));
        Ok(Self {
            challenges_dir: state_dir.join("challenges"),
            session_file: config_dir.join("session.json"),
            config_file: config_dir.join("config.toml"),
            defaults_file: config_dir.join("defaults.toml"),
            system_config_file: system_config_path(),
            config_dir,
            state_dir,
            no_keyring: false,
        })
    }

    pub fn create_all(&self) -> Result<()> {
        for dir in [&self.config_dir, &self.state_dir, &self.challenges_dir] {
            std::fs::create_dir_all(dir)
                .map_err(|e| TeraBoxError::Storage(format!("{}: {e}", dir.display())))?;
        }
        Ok(())
    }
}

/// The per-machine declarative layer. A hard `/etc` rather than `$XDG_CONFIG_DIRS` because that
/// variable is a list of *desktop* config roots that a NixOS system already fills with things this
/// app has no business reading, and the module that writes this file knows exactly where it puts it.
fn system_config_path() -> PathBuf {
    #[cfg(windows)]
    {
        std::env::var("PROGRAMDATA")
            .map(PathBuf::from)
            .map(|d| d.join("terabox").join("config.toml"))
            .unwrap_or_else(|_| PathBuf::from(r"C:\ProgramData\terabox\config.toml"))
    }
    #[cfg(not(windows))]
    {
        PathBuf::from("/etc/terabox/config.toml")
    }
}

/// One registered account, stored under its profile name.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Account {
    /// The identity its secrets are stored under (the account's email address). The secret store
    /// has always been keyed by this string, so the registry is a name-lookup layer over storage
    /// that already held several sessions rather than a re-keying of it.
    pub email: String,
    /// The account name reported by TeraBox (e.g. `USER[hex-id]`), cached from `auth status` so
    /// offline listings (`auth list` and the UI's profile list) can display it too.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,
    /// Store the password so an expired session can refresh itself. Opt-in, per account.
    #[serde(default)]
    pub save_password: bool,
    /// This profile's `devuid`, so two accounts never present the same device identity. Generated
    /// into the entry on first use; see [`Config::account_devuid`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub devuid: Option<String>,
    /// Per-profile download directory, beating `[defaults].target_dir` — at either layer, so a
    /// declared directory for this profile answers ahead of the user's own install-wide default —
    /// and losing to `--to`. See [`Config::target_dir_for`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_dir: Option<PathBuf>,
    /// Per-profile drive folder for share staging, beating `--save-to`'s default and losing to an
    /// explicit `--save-to`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub save_to: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Defaults {
    /// Where `terabox ls` and later downloads write.
    pub target_dir: Option<PathBuf>,
}

/// This installation's pseudo-device identity.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Device {
    /// The `devuid` desktop-style calls present. Generated once and persisted; the server does
    /// not require it to be registered (live-confirmed: a mutated, never-seen devuid passes the
    /// share-save gate), but a stable one is the honest mimicry — one id for the install's whole
    /// life.
    pub devuid: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Config {
    /// The profile commands act as when nothing else is said. Absent with accounts registered is a
    /// normal state, not an error to paper over: the user has to choose, so commands answer
    /// `NoActiveAccount` rather than picking one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active: Option<String>,
    /// Every registered account, keyed by profile name.
    #[serde(default)]
    pub accounts: BTreeMap<String, Account>,
    #[serde(default)]
    pub defaults: Defaults,
    #[serde(default)]
    pub device: Device,
    /// What the declarative layers said, read alongside this file rather than merged into it.
    /// Never serialized: `save` writes the user's file alone, and an inherited directory written
    /// there would outlive the declaration that produced it — stale the day the generation changes.
    #[serde(skip, default)]
    pub declarative: Declarative,
}

/// The download directories an installer declares beneath the config this app owns. Two files, same
/// schema: the per-user one a home-manager module symlinks, and the per-machine one NixOS puts in
/// `/etc`. Nothing else is read from them — which `deny_unknown_fields` makes true rather than
/// merely intended: an identity, an `active` profile or a device id in these files is refused, so a
/// machine-owned file can never become a second registry nobody edits by hand.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Declarative {
    #[serde(default)]
    defaults: DeclarativeDefaults,
    #[serde(default)]
    accounts: BTreeMap<String, DeclarativeAccount>,
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
struct DeclarativeDefaults {
    target_dir: Option<PathBuf>,
}

/// A per-profile overlay. It decorates a profile the registry already names; `email` is not among
/// the fields it can carry, so a declared-but-never-logged-in name stays inert instead of becoming
/// a phantom account `terabox auth status` would then trip over.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
struct DeclarativeAccount {
    target_dir: Option<PathBuf>,
}

impl Declarative {
    /// Both layers, the per-user file answering first. An absent file is not a layer; a file that
    /// exists and does not parse is `ConfigFormat`, because a generated file that fails to parse is
    /// a bug in the generation, and dropping it quietly would hide that bug behind a download
    /// directory nobody chose.
    fn load(paths: &Paths) -> Result<Self> {
        let user = Self::read_one(&paths.defaults_file)?;
        let machine = Self::read_one(&paths.system_config_file)?;
        Ok(user.filled_from(machine))
    }

    fn read_one(file: &Path) -> Result<Self> {
        match std::fs::read_to_string(file) {
            Ok(text) => toml::from_str(&text)
                .map_err(|e| TeraBoxError::ConfigFormat(format!("{}: {e}", file.display()))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(TeraBoxError::Storage(format!("{}: {e}", file.display()))),
        }
    }

    /// Fill this layer's unset fields from a lower one, per field — including over profiles this
    /// layer never mentioned, which is how two installers can each declare one account's directory.
    fn filled_from(mut self, lower: Self) -> Self {
        self.defaults.target_dir = self.defaults.target_dir.or(lower.defaults.target_dir);
        for (name, account) in lower.accounts {
            self.accounts
                .entry(name)
                .and_modify(|mine| {
                    mine.target_dir = mine.target_dir.clone().or(account.target_dir.clone())
                })
                .or_insert(account);
        }
        self
    }

    /// The declared directory for one profile, if this layer names it.
    fn profile_target_dir(&self, profile: &str) -> Option<PathBuf> {
        self.accounts.get(profile)?.target_dir.clone()
    }

    fn install_target_dir(&self) -> Option<PathBuf> {
        self.defaults.target_dir.clone()
    }
}

impl Config {
    /// Read config, or start from an empty one. A missing file is a normal first run, not an error;
    /// a malformed one is.
    ///
    /// The single-account shape this file used to have (`[account] email = …`) is refused rather
    /// than rewritten: a silent migration would put an account the user never named into the
    /// registry, and a loud one would mean editing a file they may not want touched.
    ///
    /// The declarative layers are read along with it, so every caller of `load` resolves against
    /// the whole stack; they are answered last, and never written back.
    pub fn load(paths: &Paths) -> Result<Self> {
        let mut config = Self::load_user(paths)?;
        config.declarative = Declarative::load(paths)?;
        Ok(config)
    }

    fn load_user(paths: &Paths) -> Result<Self> {
        match std::fs::read_to_string(&paths.config_file) {
            Ok(text) => {
                let value: toml::Value = toml::from_str(&text).map_err(|e| {
                    TeraBoxError::Storage(format!("{}: {e}", paths.config_file.display()))
                })?;
                if value.as_table().is_some_and(|t| t.contains_key("account")) {
                    return Err(TeraBoxError::ConfigFormat(
                        paths.config_file.display().to_string(),
                    ));
                }
                value.try_into().map_err(|e| {
                    TeraBoxError::Storage(format!("{}: {e}", paths.config_file.display()))
                })
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(TeraBoxError::Storage(format!(
                "{}: {e}",
                paths.config_file.display()
            ))),
        }
    }

    pub fn save(&self, paths: &Paths) -> Result<()> {
        paths.create_all()?;
        let text =
            toml::to_string_pretty(self).map_err(|e| TeraBoxError::Internal(e.to_string()))?;
        std::fs::write(&paths.config_file, text)
            .map_err(|e| TeraBoxError::Storage(format!("{}: {e}", paths.config_file.display())))
    }

    /// Where a download goes, below `--to` and above the working directory: this profile's own
    /// directory, then the install's, each answered by the declarative layers where the layer above
    /// leaves that step unset. Specificity first, then layer; a layer decorates a registered profile
    /// and never registers one; nothing inherited is merged into the fields above, because `save`
    /// would then persist another generation's answer. The why of each of those is
    /// `terabox-rs-architecture`, "Accounts and switching".
    pub fn target_dir_for(&self, profile: Option<&str>) -> Option<PathBuf> {
        let known = profile.filter(|name| self.accounts.contains_key(*name));
        let own = known.and_then(|name| self.accounts[name].target_dir.clone());
        let declared_profile = known.and_then(|name| self.declarative.profile_target_dir(name));
        own.or(declared_profile)
            .or_else(|| self.defaults.target_dir.clone())
            .or_else(|| self.declarative.install_target_dir())
    }

    /// The profile a command should act as. `explicit` is whatever the face resolved from
    /// `--account` and `TERABOX_ACCOUNT` — the environment belongs to the face, as `TERABOX_EMAIL`
    /// and `TERABOX_PASSWORD` already showed — leaving this layer one honest rule: the named profile,
    /// else the active one.    ///
    /// A name that is not registered is a usage error rather than a mystery session: the alternative
    /// is `AuthRequired`, which would tell someone whose `--account` is a typo to go log in.
    pub fn resolve(&self, explicit: Option<&str>) -> Result<(&str, &Account)> {
        let name = explicit.map(str::to_string).or_else(|| self.active.clone());
        match name {
            None if self.accounts.is_empty() => Err(TeraBoxError::AuthRequired),
            None => Err(TeraBoxError::NoActiveAccount(self.accounts.len())),
            Some(name) => self
                .accounts
                .get_key_value(&name)
                .map(|(key, account)| (key.as_str(), account))
                .ok_or_else(|| TeraBoxError::NoSuchAccount(name)),
        }
    }

    /// The profile owning an identity string, if one is registered. Lets a re-login land in the slot
    /// it belongs to instead of minting a second name for the same account.
    pub fn find_by_email(&self, email: &str) -> Option<&str> {
        self.accounts
            .iter()
            .find(|(_, account)| account.email == email)
            .map(|(name, _)| name.as_str())
    }

    /// Register `email` under `name`, keeping whatever device id and folders the slot already had.
    /// Choosing the name — an explicit `--as`, a derived one, or a free variant of it — is the
    /// caller's job, because only it knows whether the user typed the name or inherited it.
    pub fn upsert(&mut self, name: &str, email: &str) -> &mut Account {
        self.accounts
            .entry(name.to_string())
            .or_insert_with(|| Account {
                email: email.to_string(),
                ..Default::default()
            });
        let account = self.accounts.get_mut(name).expect("just inserted");
        account.email = email.to_string();
        account
    }

    /// A name that is free. The first collision is `-2`, so the original keeps the readable name.
    pub fn unique_name(accounts: &BTreeMap<String, Account>, base: &str) -> String {
        if !accounts.contains_key(base) {
            return base.to_string();
        }
        (2..)
            .find(|n| !accounts.contains_key(&format!("{base}-{n}")))
            .map(|n| format!("{base}-{n}"))
            .expect("usize is not exhausted")
    }

    /// Point the install at a profile. The caller has checked the name is registered.
    pub fn set_active(&mut self, name: &str) {
        self.active = Some(name.to_string());
    }

    /// Forget a profile. If it was the active one, nothing becomes active instead: silently
    /// re-pointing at a neighbouring account would run the next command as an account the user did
    /// not choose.
    pub fn remove(&mut self, name: &str) -> Option<Account> {
        if self.active.as_deref() == Some(name) {
            self.active = None;
        }
        self.accounts.remove(name)
    }

    /// This profile's `devuid`, generated on first ask. `changed` says whether the caller must
    /// persist the config to keep the id stable across runs.
    pub fn account_devuid(&mut self, name: &str) -> (String, bool) {
        let Some(account) = self.accounts.get_mut(name) else {
            // A profile that is not registered cannot have a device id; the caller resolved it from
            // this same config a moment ago, so reaching here is a bug, not a user error.
            return (generate_devuid(), false);
        };
        if let Some(id) = &account.devuid {
            return (id.clone(), false);
        }
        let id = generate_devuid();
        account.devuid = Some(id.clone());
        (id, true)
    }

    /// The install's `devuid`, generated on first ask, used only by the paths that hold no account:
    /// an anonymous `link` read still has to present a device-shaped param on a machine with zero
    /// profiles registered.
    ///
    /// `changed` says whether the caller must persist the config to keep the id stable across runs.
    pub fn devuid_or_generate(&mut self) -> (String, bool) {
        if let Some(id) = &self.device.devuid {
            return (id.clone(), false);
        }
        let id = generate_devuid();
        self.device.devuid = Some(id.clone());
        (id, true)
    }
}

/// The profile name a login gets when the user did not choose one: the email's local part, with the
/// characters that make a name awkward to type or to quote in TOML folded to `-`.
pub fn derived_name(identity: &str) -> String {
    let local = identity.split('@').next().unwrap_or(identity);
    let mut name = String::new();
    for ch in local.trim().chars() {
        if ch.is_alphanumeric() || matches!(ch, '-' | '_' | '.') {
            name.push(ch);
        } else if !name.ends_with('-') && !name.is_empty() {
            name.push('-');
        }
    }
    let name = name.trim_matches(['-', '.']).to_string();
    if name.is_empty() {
        "account".to_string()
    } else {
        name
    }
}

/// A device id in the shape the desktop dressing expects:
/// `TBIMXV2-O_<32 hex uppercase GUID>-M_0_C_00000010<cpu vendor, 4-byte-swapped, hex>`.
/// The GUID is random per install; the CPU tail is the vendor string, 4-byte-swapped and hex-encoded
/// (`AuthenticAMD` → `6874754169746E65444D4163`).
pub fn generate_devuid() -> String {
    let mut bytes = [0u8; 16];
    // A random id is the whole point; if the RNG somehow fails, a zero GUID still has the
    // shape and the server does not check uniqueness.
    let _ = getrandom::fill(&mut bytes);
    let guid: String = bytes.iter().map(|b| format!("{b:02X}")).collect();
    format!("TBIMXV2-O_{guid}-M_0_C_{}", cpu_vendor_tail())
}

/// `00000010` (a 16-byte length prefix) + the CPU vendor string with
/// each 4-byte group reversed, upper-hex. Falls back to the AMD spelling off Linux.
fn cpu_vendor_tail() -> String {
    let vendor = std::fs::read_to_string("/proc/cpuinfo")
        .ok()
        .and_then(|text| {
            text.lines().find_map(|line| {
                let (_, value) = line.split_once(':')?;
                line.starts_with("vendor_id")
                    .then(|| value.trim().to_string())
            })
        })
        .filter(|v| v.len() >= 12)
        .unwrap_or_else(|| "AuthenticAMD".to_string());
    let mut hex = String::from("00000010");
    for group in vendor.as_bytes()[..12].chunks(4) {
        for byte in group.iter().rev() {
            hex.push_str(&format!("{byte:02X}"));
        }
    }
    hex
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    /// A config dir that belongs to no real install, keyed by the test's own pid and tag.
    fn paths(tag: &str) -> Paths {
        let root =
            std::env::temp_dir().join(format!("terabox-config-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        Paths {
            config_dir: root.clone(),
            state_dir: root.join("state"),
            challenges_dir: root.join("state/challenges"),
            session_file: root.join("session.json"),
            config_file: root.join("config.toml"),
            defaults_file: root.join("defaults.toml"),
            system_config_file: root.join("system.toml"),
            no_keyring: true,
        }
    }

    fn write(paths: &Paths, text: &str) {
        std::fs::create_dir_all(&paths.config_dir).unwrap();
        std::fs::write(&paths.config_file, text).unwrap();
    }

    /// Put the two declarative layers in place. They are named apart from `write` on purpose:
    /// nothing in these tests may mistake one for the file the CLI owns.
    fn declare(paths: &Paths, user: Option<&str>, machine: Option<&str>) {
        std::fs::create_dir_all(&paths.config_dir).unwrap();
        for (file, text) in [
            (paths.defaults_file.as_path(), user),
            (paths.system_config_file.as_path(), machine),
        ] {
            match text {
                Some(text) => std::fs::write(file, text).unwrap(),
                None => {
                    let _ = std::fs::remove_file(file);
                }
            }
        }
    }

    #[test]
    fn a_declared_directory_answers_only_when_the_user_says_nothing() {
        let paths = paths("declare-defaults");
        declare(
            &paths,
            None,
            Some("[defaults]\ntarget_dir = \"/srv/downloads\"\n"),
        );
        let config = Config::load(&paths).unwrap();
        assert_eq!(
            config.target_dir_for(None),
            Some(PathBuf::from("/srv/downloads"))
        );
        assert_eq!(
            config.defaults.target_dir, None,
            "the user's own shape is untouched"
        );

        write(&paths, "[defaults]\ntarget_dir = \"/home/me/Downloads\"\n");
        let config = Config::load(&paths).unwrap();
        assert_eq!(
            config.target_dir_for(None),
            Some(PathBuf::from("/home/me/Downloads")),
            "the layer above answers first"
        );
    }

    #[test]
    fn the_per_user_layer_answers_before_the_per_machine_one() {
        let paths = paths("declare-two-layers");
        declare(
            &paths,
            Some("[defaults]\ntarget_dir = \"/home/me/Downloads\"\n"),
            Some("[defaults]\ntarget_dir = \"/srv/downloads\"\n"),
        );
        let config = Config::load(&paths).unwrap();
        assert_eq!(
            config.target_dir_for(None),
            Some(PathBuf::from("/home/me/Downloads"))
        );
    }

    #[test]
    fn a_declared_profile_directory_outranks_the_user_s_install_wide_default() {
        // The ordering that makes the module option worth having: specificity beats layer, so an
        // admin can steer one account's downloads without anyone deleting their own `[defaults]`.
        let paths = paths("declare-profile");
        write(
            &paths,
            "active = \"me\"\n[defaults]\ntarget_dir = \"/home/me/Downloads\"\n\n[accounts.me]\nemail = \"me@work.com\"\n",
        );
        declare(
            &paths,
            Some("[accounts.me]\ntarget_dir = \"/mnt/nas/media\"\n"),
            None,
        );
        let config = Config::load(&paths).unwrap();
        assert_eq!(
            config.target_dir_for(Some("me")),
            Some(PathBuf::from("/mnt/nas/media"))
        );
        assert_eq!(
            config.target_dir_for(None),
            Some(PathBuf::from("/home/me/Downloads")),
            "and nothing moved for a command with no profile"
        );

        // The person's own line for that profile still beats the declaration.
        write(
            &paths,
            "active = \"me\"\n\n[accounts.me]\nemail = \"me@work.com\"\ntarget_dir = \"/home/me/own\"\n",
        );
        let config = Config::load(&paths).unwrap();
        assert_eq!(
            config.target_dir_for(Some("me")),
            Some(PathBuf::from("/home/me/own"))
        );
    }

    #[test]
    fn a_declared_profile_never_registers_one() {
        let paths = paths("declare-phantom");
        declare(
            &paths,
            Some("[accounts.ghost]\ntarget_dir = \"/srv/ghost\"\n"),
            None,
        );
        let config = Config::load(&paths).unwrap();
        // No registry entry, so no name to resolve and no directory to answer with: the layer
        // decorates profiles, it does not mint them.
        assert!(config.accounts.is_empty());
        assert_eq!(config.target_dir_for(Some("ghost")), None);
        assert!(matches!(
            config.resolve(None),
            Err(TeraBoxError::AuthRequired)
        ));
    }

    #[test]
    fn a_layer_that_does_not_parse_is_said_so_out_loud() {
        let paths = paths("declare-malformed");
        declare(&paths, Some("[defaults\ntarget_dir = \u{201c}oops\n"), None);
        let error = Config::load(&paths).unwrap_err();
        assert_eq!(error.kind(), "ConfigFormat");
        assert!(
            error.to_string().contains("defaults.toml"),
            "which file broke has to be in the message: {error}"
        );
    }

    #[test]
    fn a_layer_cannot_name_an_identity_or_pick_a_profile() {
        let paths = paths("declare-overreach");
        for text in [
            "[accounts.me]\nemail = \"me@work.com\"\n",
            "active = \"me\"\n",
            "[device]\ndevuid = \"spoofed\"\n",
        ] {
            declare(&paths, Some(text), None);
            let error = Config::load(&paths).unwrap_err();
            assert_eq!(error.kind(), "ConfigFormat", "refused: {text}");
        }
    }

    #[test]
    fn saving_writes_back_no_inherited_directory() {
        // The guarantee the whole design rests on: a value that came from a generation must not
        // survive it in the user's file, or a stale path outranks the next declaration.
        let paths = paths("declare-no-sticky-save");
        write(
            &paths,
            "active = \"me\"\n\n[accounts.me]\nemail = \"me@work.com\"\n",
        );
        declare(
            &paths,
            Some(
                "[defaults]\ntarget_dir = \"/srv/downloads\"\n\n[accounts.me]\ntarget_dir = \"/mnt/nas\"\n",
            ),
            None,
        );
        let mut config = Config::load(&paths).unwrap();
        assert_eq!(
            config.target_dir_for(Some("me")),
            Some(PathBuf::from("/mnt/nas"))
        );
        let (devuid, fresh) = config.account_devuid("me");
        assert!(fresh);
        config.save(&paths).unwrap();
        assert!(!devuid.is_empty());

        let text = std::fs::read_to_string(&paths.config_file).unwrap();
        assert!(
            !text.contains("/srv/downloads"),
            "saved the machine's value: {text}"
        );
        assert!(
            !text.contains("/mnt/nas"),
            "saved the declared profile dir: {text}"
        );

        // And with the declaration gone, nothing is left behind from having had one.
        declare(&paths, None, None);
        let config = Config::load(&paths).unwrap();
        assert_eq!(config.target_dir_for(Some("me")), None);
    }

    #[test]
    fn a_missing_config_is_a_first_run_not_an_error() {
        let paths = paths("empty");
        let config = Config::load(&paths).unwrap();
        assert!(config.accounts.is_empty());
        assert!(matches!(
            config.resolve(None),
            Err(TeraBoxError::AuthRequired)
        ));
    }

    #[test]
    fn the_old_single_account_block_is_refused_rather_than_guessed() {
        let paths = paths("legacy");
        write(
            &paths,
            r#"[account]
name = ""
email = "me@work.com"
save_password = false
"#,
        );
        let error = Config::load(&paths).unwrap_err();
        assert_eq!(error.kind(), "ConfigFormat");
        // The remedy has to be in the message: the user's session is on disk and they need to know
        // why a command that worked yesterday says the format changed.
        assert!(error.hint().unwrap().contains("auth login --as"));
    }

    #[test]
    fn the_registry_round_trips_through_toml() {
        let paths = paths("round-trip");
        let mut config = Config::default();
        config.upsert("work", "me@work.com").devuid = Some("D1".to_string());
        config
            .upsert("anh.nguyen", "anh.nguyen@gmail.com")
            .target_dir = Some(PathBuf::from("/tmp/anh"));
        config.upsert("work", "me@work.com").save_password = true;
        config.set_active("work");
        config.save(&paths).unwrap();

        let loaded = Config::load(&paths).unwrap();
        assert_eq!(loaded.active.as_deref(), Some("work"));
        assert_eq!(loaded.accounts.len(), 2);
        // A name that needs quoting in TOML survives as a key, so a dotted local part is a legal
        // profile name rather than a format accident waiting to happen.
        assert_eq!(loaded.accounts["anh.nguyen"].email, "anh.nguyen@gmail.com");
        assert_eq!(loaded.accounts["work"].devuid.as_deref(), Some("D1"));
        assert!(loaded.accounts["work"].save_password);
        assert_eq!(
            loaded.accounts["anh.nguyen"].target_dir.as_deref().unwrap(),
            Path::new("/tmp/anh")
        );
        std::fs::remove_dir_all(&paths.config_dir).ok();
    }

    #[test]
    fn resolution_prefers_the_named_profile_then_the_active_one() {
        let paths = paths("resolve");
        let mut config = Config::default();
        config.upsert("work", "me@work.com");
        config.upsert("media", "me@media.com");
        config.set_active("media");

        let (name, _) = config.resolve(Some("work")).unwrap();
        assert_eq!(name, "work");
        let (name, _) = config.resolve(None).unwrap();
        assert_eq!(name, "media");
        // A name that is not registered is a usage mistake, and saying so beats reporting "not
        // authenticated" to someone whose only problem was a typo.
        assert_eq!(
            config.resolve(Some("wrok")).unwrap_err().kind(),
            "NoSuchAccount"
        );
        std::fs::remove_dir_all(&paths.config_dir).ok();
    }

    #[test]
    fn accounts_without_an_active_one_ask_for_a_choice() {
        let paths = paths("no-active");
        let mut config = Config::default();
        config.upsert("work", "me@work.com");
        // No fallback to the sole profile: with more than one account the user picks, and the
        // contract is that a command never runs as an account nobody chose.
        assert_eq!(config.resolve(None).unwrap_err().kind(), "NoActiveAccount");
        std::fs::remove_dir_all(&paths.config_dir).ok();
    }

    #[test]
    fn logging_out_clears_the_pointer_it_held() {
        let paths = paths("remove");
        let mut config = Config::default();
        config.upsert("work", "me@work.com");
        config.upsert("media", "me@media.com");
        config.set_active("work");

        // Logging out a neighbour leaves the choice alone; logging out of the active one leaves
        // nothing chosen rather than silently re-pointing at the account next in the map.
        assert!(config.remove("media").is_some());
        assert_eq!(config.active.as_deref(), Some("work"));
        assert!(config.remove("work").is_some());
        assert_eq!(config.active, None);
        assert_eq!(config.resolve(None).unwrap_err().kind(), "AuthRequired");
        std::fs::remove_dir_all(&paths.config_dir).ok();
    }

    #[test]
    fn each_profile_gets_its_own_device_id_and_keeps_it() {
        let paths = paths("devuid");
        let mut config = Config::default();
        config.upsert("work", "me@work.com");
        config.upsert("media", "me@media.com");

        let (work, fresh) = config.account_devuid("work");
        assert!(fresh, "first ask mints the id");
        let (media, _) = config.account_devuid("media");
        assert_ne!(work, media, "two profiles must not share a device id");
        assert_eq!(
            config.accounts["work"].devuid.as_deref(),
            Some(work.as_str())
        );
        assert_eq!(
            config.accounts["media"].devuid.as_deref(),
            Some(media.as_str())
        );
        // Stable across calls, and never the install's anonymous id.
        assert_eq!(config.account_devuid("work").0, work);
        let (install, _) = config.devuid_or_generate();
        assert_ne!(install, work);
        assert_ne!(install, media);
        std::fs::remove_dir_all(&paths.config_dir).ok();
    }

    #[test]
    fn names_are_derived_from_the_local_part_and_collide_away_from_each_other() {
        assert_eq!(
            derived_name("tb3.attest017@simplelogin.fr"),
            "tb3.attest017"
        );
        // The characters that would make a key awkward to quote or a name awkward to type fold to
        // `-`, and the edges are trimmed rather than left dangling.
        assert_eq!(derived_name("Anh Nguyen+work@gmail.com"), "Anh-Nguyen-work");
        assert_eq!(derived_name(".weird."), "weird");
        // When the identity has no `@`, the whole string is taken as the local part.
        assert_eq!(derived_name("browser"), "browser");
        assert_eq!(derived_name("@example.com"), "account");

        let mut accounts = BTreeMap::new();
        accounts.insert("me".to_string(), Account::default());
        accounts.insert("me-2".to_string(), Account::default());
        assert_eq!(Config::unique_name(&accounts, "me"), "me-3");
        assert_eq!(Config::unique_name(&accounts, "other"), "other");
    }

    #[test]
    fn finding_by_identity_finds_the_slot_a_re_login_belongs_in() {
        let mut config = Config::default();
        config.upsert("tb3.attest017", "tb3@simplelogin.fr");
        config.upsert("work", "me@work.com");
        assert_eq!(
            config.find_by_email("tb3@simplelogin.fr"),
            Some("tb3.attest017")
        );
        assert_eq!(config.find_by_email("never@logged.in"), None);
    }
}
