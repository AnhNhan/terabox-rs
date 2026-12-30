use super::{
    Fetch, Kind, MINT_BACKOFF_MAX, MINT_RETRIES, MINT_SPREAD, Put, SearchQuery, ShareCreate,
    TeraBoxError, announced_quantity_limit, delete_guard, delete_items, drive_join, folder_guard,
    link_lookahead, mint_retry_delay, path_batches, plan_put, retryable_link_error, share_pwd_ok,
    transfer_hit_quota, vip_flag_from,
};
use super::{Ops, Session};

// A transport failure is worth one re-minted link; an understood refusal is not — retrying a
// 400 with a fresh link would just fail again and cost a round trip.
#[test]
fn only_transport_failures_are_retryable() {
    assert!(retryable_link_error(&TeraBoxError::Stalled {
        idle_secs: 60
    }));
    assert!(retryable_link_error(&TeraBoxError::HttpStatus {
        status: 403,
        snippet: String::new(),
    }));
    assert!(retryable_link_error(&TeraBoxError::HttpStatus {
        status: 503,
        snippet: String::new(),
    }));
    assert!(!retryable_link_error(&TeraBoxError::HttpStatus {
        status: 400,
        snippet: String::new(),
    }));
    assert!(!retryable_link_error(&TeraBoxError::FileGone));
    assert!(!retryable_link_error(&TeraBoxError::ShareVerifyRequired));
}

#[test]
fn the_announced_allowance_sets_the_batch() {
    let free = serde_json::json!({"errno": 0, "quantity_limit": 20});
    assert_eq!(announced_quantity_limit(&free), Some(20));
    let paid = serde_json::json!({"errno": 0, "quantity_limit": 500});
    assert_eq!(announced_quantity_limit(&paid), Some(500));
    // Absent or zero means "nothing announced": keep the current batch.
    assert_eq!(
        announced_quantity_limit(&serde_json::json!({"errno": 0})),
        None
    );
    assert_eq!(
        announced_quantity_limit(&serde_json::json!({"quantity_limit": 0})),
        None
    );
}

#[test]
fn quota_refusal_is_spotted_top_level_and_per_item() {
    assert!(transfer_hit_quota(&serde_json::json!({"errno": 120})));
    assert!(transfer_hit_quota(
        &serde_json::json!({"errno": 17, "info": [{"errno": 4}, {"errno": 120}]})
    ));
    assert!(!transfer_hit_quota(
        &serde_json::json!({"errno": 17, "info": [{"errno": 4}]})
    ));
}

#[test]
fn vip_flag_reads_both_spellings_and_never_overflows() {
    let vip = serde_json::json!({"data": {"member_info": {"is_vip": 1, "vip_level": 2}}});
    assert_eq!(vip_flag_from(&vip), Some(2));
    let anon = serde_json::json!({"data": {}});
    assert_eq!(vip_flag_from(&anon), None);
    let huge = serde_json::json!({"data": {"member_info": {"vip_level": 99999}}});
    assert_eq!(vip_flag_from(&huge), Some(u8::MAX));
}
// The batching is what stands between a 645-file folder and an HTML 414 that reads as
// "every file failed": every index exactly once, in order, every batch under budget.
#[test]
fn batches_cover_everything_and_stay_under_the_url_budget() {
    let paths: Vec<String> = (0..645)
        .map(|i| format!("/terabox-rs/Rakuten Drive(2026-11-10 06-53-54)/038A{i:04}.JPG"))
        .collect();
    let batches = path_batches(&paths, String::as_str);
    assert!(batches.len() > 1, "realistic share paths must split");
    assert_eq!(batches.concat(), (0..645).collect::<Vec<_>>());
    for batch in &batches {
        assert!(
            batch.len() <= super::TARGET_MAX_ITEMS,
            "batch has {} items, over limit",
            batch.len()
        );
        let json: Vec<&str> = batch.iter().map(|&i| paths[i].as_str()).collect();
        let encoded: usize = serde_json::to_string(&json)
            .expect("json")
            .bytes()
            .map(|b| {
                if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
                    1
                } else {
                    3
                }
            })
            .sum();
        assert!(
            encoded <= super::TARGET_URL_BUDGET,
            "batch encodes to {encoded} bytes, over budget"
        );
    }
}

#[test]
fn one_overlong_path_is_its_own_batch_not_a_hang() {
    let paths = vec!["/x".to_string() + &"y".repeat(9000), "small".to_string()];
    assert_eq!(path_batches(&paths, String::as_str), vec![vec![0], vec![1]]);
}

#[test]
fn an_empty_list_is_no_batches() {
    let none: Vec<String> = Vec::new();
    assert!(path_batches(&none, String::as_str).is_empty());
}

#[test]
fn short_paths_still_cap_each_batch_at_the_item_limit() {
    let paths: Vec<String> = (0..201)
        .map(|i| format!("/chaewon 260814 ON2/kcw{i}.JPG"))
        .collect();
    let batches = path_batches(&paths, String::as_str);
    let sizes: Vec<usize> = batches.iter().map(Vec::len).collect();
    assert_eq!(sizes, vec![100, 100, 1]);
    assert_eq!(batches.concat(), (0..201).collect::<Vec<_>>());
    for batch in &batches {
        let json: Vec<&str> = batch.iter().map(|&i| paths[i].as_str()).collect();
        let encoded = super::encoded_len(&serde_json::to_string(&json).expect("json"));
        assert!(
            encoded <= super::TARGET_URL_BUDGET,
            "batch encodes to {encoded} bytes, over budget"
        );
    }
}

#[test]
fn json_escaped_paths_stay_under_the_url_budget() {
    // Quotes and backslashes expand when serialized to JSON (`\"` / `\\`), so batch sizing must
    // measure the JSON-escaped string rather than the raw path bytes.
    let paths: Vec<String> = (0..120)
        .map(|i| format!(r#"/dir/"quoted\{i}\name\"with\"escapes".jpg"#))
        .collect();
    let batches = path_batches(&paths, String::as_str);
    assert!(batches.len() > 1);
    assert_eq!(batches.concat(), (0..120).collect::<Vec<_>>());
    for batch in &batches {
        assert!(batch.len() <= super::TARGET_MAX_ITEMS);
        let json: Vec<&str> = batch.iter().map(|&i| paths[i].as_str()).collect();
        let encoded = super::encoded_len(&serde_json::to_string(&json).expect("json"));
        assert!(
            encoded <= super::TARGET_URL_BUDGET,
            "escaped batch encodes to {encoded} bytes, over budget"
        );
    }
}

fn fetch(recursive: bool, allow_root: bool) -> Fetch {
    Fetch {
        recursive,
        allow_root,
        ..Default::default()
    }
}

#[test]
fn a_folder_needs_saying_so() {
    assert!(matches!(
        folder_guard("/stuff", &fetch(false, false)),
        Some(TeraBoxError::NeedsRecursive(_))
    ));
    assert!(folder_guard("/stuff", &fetch(true, false)).is_none());
}

// The reason `--allow-root` exists: `-r` alone must not be one flag from pulling the whole drive.
#[test]
fn the_root_needs_both_flags() {
    assert!(matches!(
        folder_guard("/", &fetch(false, true)),
        Some(TeraBoxError::NeedsRecursive(_))
    ));
    assert!(matches!(
        folder_guard("/", &fetch(true, false)),
        Some(TeraBoxError::DriveRoot(_))
    ));
    assert!(folder_guard("/", &fetch(true, true)).is_none());
}

#[test]
fn a_folder_inside_the_root_still_only_needs_r() {
    assert!(folder_guard("/stuff/deep", &fetch(true, false)).is_none());
}

// The delete guard is stricter than the fetch guard on purpose: a whole-drive pull can be
// re-run, a whole-drive delete cannot, so no flag combination may name the root.
#[test]
fn the_root_is_never_deletable() {
    assert!(matches!(
        delete_guard(&["/".to_string()]),
        Some(TeraBoxError::DriveRoot(_))
    ));
    // Normalisation runs inside the guard, so a slashless spelling of the root is caught too.
    assert!(matches!(
        delete_guard(&["stuff".to_string(), "/".to_string()]),
        Some(TeraBoxError::DriveRoot(_))
    ));
    assert!(delete_guard(&["/stuff".to_string()]).is_none());
    assert!(delete_guard(&[]).is_some());
}

// A partial filemanager answer is read per item, so one vanished path does not sink its
// batch-mates; an answer with no per-item truth is signalled as one whole-batch refusal.
#[test]
fn a_partial_delete_answer_is_read_per_item() {
    let batch = vec!["/a".to_string(), "/b".to_string()];
    let partial = serde_json::json!({
        "errno": 17,
        "info": [{"path": "/a", "errno": 0}, {"path": "/b", "errno": -9}]
    });
    assert_eq!(
        delete_items(&partial, &batch).expect("rows"),
        vec![("/a".to_string(), 0), ("/b".to_string(), -9)]
    );
    // An item that echoes no path is matched back by request order.
    let ordered = serde_json::json!({"errno": 17, "info": [{"errno": 0}, {"errno": 12}]});
    assert_eq!(
        delete_items(&ordered, &batch).expect("rows"),
        vec![("/a".to_string(), 0), ("/b".to_string(), 12)]
    );
    assert!(delete_items(&serde_json::json!({"errno": 2}), &batch).is_none());
    assert!(delete_items(&serde_json::json!({"errno": 17, "info": []}), &batch).is_none());
}

// The access-code rule the service enforces at its own dialog: four alphanumerics, and four
// *characters* rather than four bytes, so a multi-byte code is refused rather than truncated.
#[test]
fn an_access_code_is_four_alphanumerics() {
    assert!(share_pwd_ok("ab12"));
    assert!(share_pwd_ok("ZZZZ"));
    assert!(!share_pwd_ok("ab1"));
    assert!(!share_pwd_ok("ab123"));
    assert!(!share_pwd_ok("ab-1"));
    assert!(!share_pwd_ok("ab 1"));
    assert!(!share_pwd_ok("äb12"));
}

// --- the account registry -------------------------------------------------------
//
// These tests write the on-disk config themselves, which also pins the file format: a rename of
// a TOML key is a user-visible breakage, not a refactor.

use crate::config::Config;
use crate::secrets::{SecretStore, StoredSession};
use std::collections::BTreeMap;

/// A config dir that belongs to no real install, with the keyring probe off so no test can put a
/// secret in the machine's real keyring.
fn sandbox(tag: &str) -> crate::config::Paths {
    static INIT: std::sync::Once = std::sync::Once::new();
    INIT.call_once(|| unsafe { std::env::set_var("TERABOX_NO_KEYRING", "1") });
    let root = std::env::temp_dir().join(format!("terabox-accounts-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    crate::config::Paths {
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

fn registry(paths: &crate::config::Paths, profiles: &[(&str, &str)], active: Option<&str>) {
    let mut config = Config::default();
    for (name, email) in profiles {
        config.upsert(name, email);
    }
    if let Some(name) = active {
        config.set_active(name);
    }
    config.save(paths).expect("save registry");
}

fn seed_session(paths: &crate::config::Paths, email: &str) {
    SecretStore::File(paths.session_file.clone())
        .save_session(&StoredSession {
            email: email.to_string(),
            cookies: BTreeMap::from([("ndus".to_string(), "TOKEN".to_string())]),
            saved_at: 1_700_000_000,
        })
        .expect("seed session");
}

async fn ops_in(paths: &crate::config::Paths) -> Ops {
    Ops::new(paths.clone(), None).await.expect("ops")
}

fn cleanup(paths: &crate::config::Paths) {
    let _ = std::fs::remove_dir_all(&paths.config_dir);
    let _ = std::fs::remove_dir_all(&paths.state_dir);
}

/// A folder larger than one server page must list whole: the live `api/list` answers at most
/// its page and silently truncates the rest, so `list` walks `start` until a page comes back
/// short (or the ask is filled). The mock is a 260-entry folder behind a 200-per-call answer.
#[tokio::test]
async fn a_folder_beyond_one_page_lists_whole() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[derive(Clone)]
    struct Paged;
    impl wiremock::Respond for Paged {
        fn respond(&self, request: &wiremock::Request) -> wiremock::ResponseTemplate {
            let number = |name: &str| -> usize {
                request
                    .url
                    .query_pairs()
                    .find(|(k, _)| k == name)
                    .and_then(|(_, v)| v.parse().ok())
                    .unwrap_or(0)
            };
            let start = number("start");
            let want = number("limit");
            let list: Vec<serde_json::Value> = (start..(start + want).min(260))
                .map(|i| {
                    serde_json::json!({
                        "server_filename": format!("f{i}.bin"),
                        "path": format!("/big/f{i}.bin"),
                        "isdir": 0,
                        "size": i,
                    })
                })
                .collect();
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"errno": 0, "list": list}))
        }
    }

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/list"))
        .respond_with(Paged)
        .mount(&server)
        .await;
    let paths = sandbox("list-page");
    let ops = mocked_ops(&server, &paths).await;
    let entries = ops.list(None, "/big", 5000).await.expect("paged listing");
    assert_eq!(entries.len(), 260, "the whole folder, not the first page");
    assert_eq!(entries[259].name, "f259.bin");
    // The asked bound still holds across pages: a `--limit` smaller than the folder stops the
    // walk wherever it lands, never runs past the number.
    let fewer = ops.list(None, "/big", 210).await.expect("bounded listing");
    assert_eq!(fewer.len(), 210);
    cleanup(&paths);
}

#[tokio::test]
async fn several_accounts_without_an_active_one_ask_which_to_act_as() {
    let paths = sandbox("no-active");
    registry(
        &paths,
        &[("work", "me@work.com"), ("media", "me@media.com")],
        None,
    );
    let ops = ops_in(&paths).await;
    // The answer comes from the registry, before any request: a network failure would say
    // something else entirely, and a silent pick of one account would say something worse.
    let error = ops.list(None, "/", 10).await.unwrap_err();
    assert_eq!(error.kind(), "NoActiveAccount");
    assert!(error.hint().unwrap().contains("auth switch"));
    cleanup(&paths);
}

#[tokio::test]
async fn naming_an_unregistered_profile_is_a_usage_mistake_not_a_missing_session() {
    let paths = sandbox("typo");
    registry(&paths, &[("work", "me@work.com")], Some("work"));
    let ops = ops_in(&paths).await;
    // `AuthRequired` here would send someone with a typo in `--account` off to log in a third
    // account; the names are what they need.
    let error = ops.list(Some("wrok"), "/", 10).await.unwrap_err();
    assert_eq!(error.kind(), "NoSuchAccount");
    assert!(error.hint().unwrap().contains("auth list"));
    cleanup(&paths);
}

#[tokio::test]
async fn listing_profiles_reads_the_registry_and_never_the_server() {
    let paths = sandbox("list");
    registry(
        &paths,
        &[("work", "me@work.com"), ("media", "me@media.com")],
        Some("work"),
    );
    seed_session(&paths, "me@work.com");
    let ops = ops_in(&paths).await;
    let rows = ops.auth_list().expect("list");
    assert_eq!(rows.len(), 2);
    let work = rows.iter().find(|row| row.profile == "work").unwrap();
    assert!(work.active && work.signed_in && work.secret_store == "session file");
    // A profile a challenge left half-finished has a name but no session, and the listing says
    // so rather than looking like a usable account.
    let media = rows.iter().find(|row| row.profile == "media").unwrap();
    assert!(!media.active && !media.signed_in && media.signed_in_at.is_none());
    cleanup(&paths);
}

#[tokio::test]
async fn switching_moves_the_pointer_and_logging_out_forgets_the_account() {
    let paths = sandbox("switch-logout");
    registry(
        &paths,
        &[("work", "me@work.com"), ("media", "me@media.com")],
        Some("work"),
    );
    seed_session(&paths, "me@work.com");
    seed_session(&paths, "me@media.com");
    let store = SecretStore::File(paths.session_file.clone());
    store
        .save_password("me@media.com", "hunter2")
        .expect("seed password");
    let ops = ops_in(&paths).await;

    ops.auth_switch("media").expect("switch");
    assert!(
        ops.auth_switch("nope")
            .is_err_and(|e| e.kind() == "NoSuchAccount")
    );

    // No name means the active profile, and its secrets go with it: an opted-in password left
    // behind would let a logged-out account sign itself back in.
    let removed = ops.auth_logout(None, false).expect("logout");
    assert_eq!(removed, vec!["media".to_string()]);
    assert!(store.load_session("me@media.com").unwrap().is_none());
    assert!(store.load_password("me@media.com").unwrap().is_none());
    // The neighbour is untouched, and nothing is active now rather than silently re-pointed.
    assert!(store.load_session("me@work.com").unwrap().is_some());
    let rows = ops.auth_list().expect("list");
    assert_eq!(rows.len(), 1);
    assert!(!rows[0].active);
    cleanup(&paths);
}

#[tokio::test]
async fn logging_out_every_account_leaves_an_empty_registry() {
    let paths = sandbox("logout-all");
    registry(
        &paths,
        &[("work", "me@work.com"), ("media", "me@media.com")],
        Some("work"),
    );
    seed_session(&paths, "me@work.com");
    let ops = ops_in(&paths).await;
    let removed = ops.auth_logout(None, true).expect("logout --all");
    assert_eq!(removed, vec!["media".to_string(), "work".to_string()]);
    assert!(ops.auth_list().expect("list").is_empty());
    // Back to a bare install: the error is "not authenticated", not "no active account".
    assert_eq!(
        ops.list(None, "/", 10).await.unwrap_err().kind(),
        "AuthRequired"
    );
    cleanup(&paths);
}

#[tokio::test]
async fn re_login_over_a_name_holding_another_account_needs_force() {
    let paths = sandbox("slot");
    registry(
        &paths,
        &[("work", "me@work.com"), ("me", "me@media.com")],
        Some("work"),
    );
    let ops = ops_in(&paths).await;

    // Same identity, same name: a refresh, which is how a dead session gets revived without any
    // ceremony.
    assert_eq!(
        ops.login_slot("me@work.com", Some("work"), false).unwrap(),
        "work"
    );
    // A different identity in that slot is the mistyped `--as` the flag is guarded against, and
    // the error names the account that would be destroyed.
    let error = ops
        .login_slot("someone@media.com", Some("work"), false)
        .unwrap_err();
    assert_eq!(error.kind(), "ProfileExists");
    assert!(error.to_string().contains("***"), "{error}");
    assert_eq!(
        ops.login_slot("someone@media.com", Some("work"), true)
            .unwrap(),
        "work"
    );
    // Nothing named: the slot that already holds this identity, then a derived name that cannot
    // land on top of a neighbour's.
    assert_eq!(ops.login_slot("me@media.com", None, false).unwrap(), "me");
    assert_eq!(
        ops.login_slot("me@second.com", None, false).unwrap(),
        "me-2"
    );
    cleanup(&paths);
}

#[tokio::test]
async fn each_profile_puts_its_own_device_id_on_an_authenticated_call() {
    use crate::wire::WireClient;
    use crate::wire::endpoints::Endpoints;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    // One file behind a share link, and a `share/download` that refuses with the verify gate:
    // that refusal is what routes the run into the save-to-drive fallback, which is where the
    // desktop dressing (and so the device id) is actually put on the wire.
    let answers = [
        (
            "GET",
            "/api/shorturlinfo",
            serde_json::json!({"errno": 0, "title": "one", "fcount": 1,
                 "sign": "SIGN", "timestamp": 1_700_000_000}),
        ),
        (
            "GET",
            "/share/list",
            serde_json::json!({"errno": 0, "share_id": "77", "uk": "88",
                 "list": [{"fs_id": 9, "server_filename": "a.bin", "path": "/a.bin",
                           "size": 3, "isdir": 0}]}),
        ),
        (
            "POST",
            "/share/download",
            serde_json::json!({"errno": 400_810}),
        ),
        (
            "GET",
            "/api/filemetas",
            serde_json::json!({"errno": 12, "info": [{"errno": -9}]}),
        ),
        // The push/stage folder probe reads existence from listings: an empty root says
        // "nothing of that name is here", which is the whole story these tests need.
        (
            "GET",
            "/api/list",
            serde_json::json!({"errno": 0, "list": []}),
        ),
        ("POST", "/api/create", serde_json::json!({"errno": 0})),
        (
            "POST",
            "/share/transfer",
            serde_json::json!({"errno": 121, "info": []}),
        ),
    ];
    for (verb, at, body) in answers {
        Mock::given(method(verb))
            .and(path(at))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(&server)
            .await;
    }

    let paths = sandbox("devuid");
    let mut config = Config::default();
    config.device.devuid = Some("INSTALL-DEVICE".to_string());
    config.upsert("work", "me@work.com").devuid = Some("WORK-DEVICE".to_string());
    config.upsert("media", "me@media.com").devuid = Some("MEDIA-DEVICE".to_string());
    config.set_active("work");
    config.save(&paths).expect("save registry");
    seed_session(&paths, "me@work.com");
    seed_session(&paths, "me@media.com");

    let wire = WireClient::new(
        Endpoints {
            host: url::Url::parse(&server.uri()).expect("mock url"),
        },
        None,
    )
    .await
    .expect("wire");
    let ops = Ops {
        session: Session::new(wire, paths.clone()),
        cache: std::sync::Arc::new(crate::cache::ListingCache::new(&paths, false)),
        paths: paths.clone(),
        vip: std::sync::Mutex::new(std::collections::HashMap::new()),
        active_identity: std::sync::Mutex::new(None),
        transfer_pool: std::sync::Arc::new(super::TransferPool::new()),
    };

    let fetch = Fetch {
        to: Some(paths.state_dir.join("out")),
        ..Default::default()
    };
    // Both runs end at the mocked save refusal, which is the point: the walk only has to reach
    // the dressed calls for their query params to be inspectable.
    for profile in ["work", "media"] {
        let error = ops
            .get_share(
                Some(profile),
                "https://1024terabox.com/s/1AbCdEf",
                &fetch,
                &crate::progress::silent(),
            )
            .await
            .unwrap_err();
        assert_eq!(
            error.kind(),
            "Server",
            "{profile}: the mock refuses the save"
        );
    }

    let requests = server.received_requests().await.expect("requests");
    let presented = |at: &str| -> Vec<String> {
        requests
            .iter()
            .filter(|r| r.url.path() == at)
            .filter_map(|r| {
                r.url
                    .query_pairs()
                    .find(|(key, _)| key == "devuid")
                    .map(|(_, value)| value.to_string())
            })
            .collect()
    };
    // Reading the link stays anonymous even inside a signed-in run, so it presents the install's
    // identity on every call and never a profile's.
    let listings = presented("/share/list");
    assert!(
        listings.iter().all(|id| id == "INSTALL-DEVICE"),
        "anonymous share reads presented {listings:?}"
    );
    assert_eq!(listings.len(), 4, "two runs, two listings each");
    // The calls that carry the session carry the acting profile's id, in the order the two runs
    // happened: this is the mix one profile-per-install would have made impossible.
    assert_eq!(
        presented("/share/download"),
        ["WORK-DEVICE", "MEDIA-DEVICE"]
    );
    assert_eq!(presented("/api/create"), ["WORK-DEVICE", "MEDIA-DEVICE"]);
    cleanup(&paths);
}

/// The mocked share chain both save-batching tests share: a flat share of `file_count`
/// 3-byte files, a direct route that is gated (so the run falls back to the save route
/// under test), staged checks that find nothing staged, and a fetch phase that serves
/// every file's bytes from the mock server itself.
async fn mount_share_chain(server: &wiremock::MockServer, file_count: usize) {
    use wiremock::matchers::{method, path, path_regex, query_param};
    use wiremock::{Mock, ResponseTemplate};

    Mock::given(method("GET"))
        .and(path("/api/shorturlinfo"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "errno": 0, "title": "bulk", "fcount": file_count,
            "sign": "SIGN", "timestamp": 1_700_000_000
        })))
        .mount(server)
        .await;
    let list: Vec<serde_json::Value> = (0..file_count)
        .map(|i| {
            serde_json::json!({
                "fs_id": 1000 + i as u64,
                "server_filename": format!("f{i:03}.bin"),
                "path": format!("/f{i:03}.bin"),
                "size": 3,
                "isdir": 0
            })
        })
        .collect();
    Mock::given(method("GET"))
        .and(path("/share/list"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "errno": 0, "share_id": "77", "uk": "88", "list": list
        })))
        .mount(server)
        .await;
    Mock::given(method("POST"))
        .and(path("/share/download"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"errno": 400810})),
        )
        .mount(server)
        .await;
    // With `dlink=1` it feeds the fetch phase; bare, it is the staged check answering
    // "nothing staged yet".
    Mock::given(method("GET"))
        .and(path("/api/filemetas"))
        .and(query_param("dlink", "1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "errno": 0,
            "info": [{"dlink": format!("{}/dl/f", server.uri()), "size": 3}]
        })))
        .with_priority(1)
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/filemetas"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "errno": 12, "info": [{"errno": -9}]
        })))
        .with_priority(2)
        .mount(server)
        .await;
    // Folder existence for the stage walk arrives from listings; an empty answer means the
    // stage and its subfolders are all missing, which is what these share tests model.
    Mock::given(method("GET"))
        .and(path("/api/list"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "errno": 0, "list": []
        })))
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path_regex("^/dl/"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(b"abc".to_vec()))
        .mount(server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/create"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"errno": 0})))
        .mount(server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/filemanager"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"errno": 0})))
        .mount(server)
        .await;
}

/// An Ops over the mock server with one signed-in profile, wired like the live client.
/// Ops wired to a mock server, with the rate-limit waits shortened to nothing.
///
/// The schedule under test is the *policy*, not the clock: a refused page costs 1 s + 2 s + 4 s
/// in production, and a suite that waited them out would spend its time sleeping. Tests that
/// need the real figures assert them as constants instead.
/// The suite's rate-limit schedule: the policy without the clock.
static FAST_WAITS: [std::time::Duration; 3] = [
    std::time::Duration::from_millis(5),
    std::time::Duration::from_millis(5),
    std::time::Duration::from_millis(5),
];

async fn mocked_ops(server: &wiremock::MockServer, paths: &crate::config::Paths) -> Ops {
    mocked_ops_with_waits(server, paths, &FAST_WAITS).await
}

async fn mocked_ops_with_waits(
    server: &wiremock::MockServer,
    paths: &crate::config::Paths,
    waits: &'static [std::time::Duration],
) -> Ops {
    use crate::wire::WireClient;
    use crate::wire::endpoints::Endpoints;
    let mut config = Config::default();
    config.device.devuid = Some("INSTALL-DEVICE".to_string());
    config.upsert("work", "me@work.com").devuid = Some("WORK-DEVICE".to_string());
    config.set_active("work");
    config.save(paths).expect("save registry");
    seed_session(paths, "me@work.com");
    let wire = WireClient::new(
        Endpoints {
            host: url::Url::parse(&server.uri()).expect("mock url"),
        },
        None,
    )
    .await
    .expect("wire")
    .with_rate_limit_waits(waits);
    Ops {
        session: Session::new(wire, paths.clone()),
        // Memory only: these tests own their paths, and a cache that reaches for a keyring
        // would make a green suite depend on the machine it runs on.
        cache: std::sync::Arc::new(crate::cache::ListingCache::new(paths, false)),
        paths: paths.clone(),
        vip: std::sync::Mutex::new(std::collections::HashMap::new()),
        active_identity: std::sync::Mutex::new(None),
        transfer_pool: std::sync::Arc::new(super::TransferPool::new()),
    }
}

/// The fsidlist length of every transfer the server saw, in order.
async fn transfer_batch_sizes(server: &wiremock::MockServer) -> Vec<usize> {
    server
        .received_requests()
        .await
        .expect("requests")
        .iter()
        .filter(|r| r.url.path() == "/share/transfer")
        .map(|r| {
            let fsidlist = r
                .url
                .query_pairs()
                .find(|(key, _)| key == "fsidlist")
                .map(|(_, value)| value.to_string())
                .expect("fsidlist in the query");
            serde_json::from_str::<Vec<u64>>(&fsidlist)
                .expect("fsidlist json")
                .len()
        })
        .collect()
}

#[tokio::test]
async fn a_premium_allowance_widens_the_save_batches() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    mount_share_chain(&server, 60).await;
    // Every save succeeds and announces the paid allowance; the first batch is the free
    // default (20), the second must carry ALL 40 remaining files in one request rather
    // than two more 20s.
    Mock::given(method("POST"))
        .and(path("/share/transfer"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "errno": 0, "quantity_limit": 500
        })))
        .expect(2..)
        .mount(&server)
        .await;

    let paths = sandbox("batch-wide");
    let ops = mocked_ops(&server, &paths).await;
    let fetch = Fetch {
        to: Some(paths.state_dir.join("out")),
        recursive: true,
        ..Default::default()
    };
    let report = ops
        .get_share(
            Some("work"),
            "https://1024terabox.com/s/1AbCdEf",
            &fetch,
            &crate::progress::silent(),
        )
        .await
        .expect("share pulled through the fallback route");
    assert_eq!(report.files.len(), 60);
    assert_eq!(transfer_batch_sizes(&server).await, vec![20, 40]);
    cleanup(&paths);
}

#[tokio::test]
async fn a_quota_refusal_shrinks_the_batch_and_retries_the_same_range() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    mount_share_chain(&server, 25).await;
    // The first 20-file batch is refused per-item with the quota errno (120): the client
    // must shrink to 10 and resend the same range — never skip the refused files — then
    // finish the tail at the announced allowance.
    Mock::given(method("POST"))
        .and(path("/share/transfer"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "errno": 17, "info": [{"errno": 120, "path": "/f000.bin"}], "quantity_limit": 20
        })))
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/share/transfer"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "errno": 0, "quantity_limit": 20
        })))
        .with_priority(2)
        .mount(&server)
        .await;

    let paths = sandbox("batch-shrink");
    let ops = mocked_ops(&server, &paths).await;
    let fetch = Fetch {
        to: Some(paths.state_dir.join("out")),
        recursive: true,
        ..Default::default()
    };
    let report = ops
        .get_share(
            Some("work"),
            "https://1024terabox.com/s/1AbCdEf",
            &fetch,
            &crate::progress::silent(),
        )
        .await
        .expect("share pulled after the shrink");
    assert_eq!(report.files.len(), 25);
    // 20 refused → retry the same range at 10 → the announced 20 covers the 15-file tail.
    assert_eq!(transfer_batch_sizes(&server).await, vec![20, 10, 15]);
    cleanup(&paths);
}

#[tokio::test]
async fn a_resumed_share_pull_mints_no_new_links() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    mount_share_chain(&server, 3).await;
    // Unlike the batching tests, the direct route is open here: share/download answers
    // dlinks. Exactly three calls may ever happen — one per file, on the first run.
    Mock::given(method("POST"))
        .and(path("/share/download"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "errno": 0, "dlink": format!("{}/dl/f", server.uri())
        })))
        .with_priority(1)
        .expect(3)
        .mount(&server)
        .await;

    let paths = sandbox("resume");
    let ops = mocked_ops(&server, &paths).await;
    let fetch = Fetch {
        to: Some(paths.state_dir.join("out")),
        recursive: true,
        ..Default::default()
    };
    let link = "https://1024terabox.com/s/1AbCdEf";
    let reporter = crate::progress::silent();

    let first = ops
        .get_share(Some("work"), link, &fetch, &reporter)
        .await
        .expect("first pull");
    assert_eq!(first.files.len(), 3);
    assert!(
        first
            .files
            .iter()
            .all(|o| o.disposition == crate::transfer::Disposition::Downloaded)
    );

    // The resume: every file is already on disk, so the run must report all three as
    // complete without a single share/download call — the `expect(3)` above fails the
    // test if the resume re-mints even one link.
    let second = ops
        .get_share(Some("work"), link, &fetch, &reporter)
        .await
        .expect("resumed pull");
    assert_eq!(second.files.len(), 3);
    assert!(
        second
            .files
            .iter()
            .all(|o| o.disposition == crate::transfer::Disposition::AlreadyComplete)
    );
    cleanup(&paths);
}

// --- protected shares ---------------------------------------------------------------
//
// `share/verify` is the unlock a protected link needs before any read. The endpoint shape is
// unconfirmed-live, so these pin the client
// half of the contract — the surl spelling, the trimmed form pwd, the ticket riding later
// requests, the errno map — not a server behaviour nobody has confirmed live yet.

/// The verify answer a protected-share test mounts: errno 0 with the given randsk, and a
/// Set-Cookie the jar absorbs before the explicit BDCLND seed replaces it.
async fn mount_verify(server: &wiremock::MockServer, randsk: &str) {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, ResponseTemplate};
    Mock::given(method("POST"))
        .and(path("/share/verify"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("set-cookie", "BDCLND=STALE; Path=/")
                .set_body_json(serde_json::json!({"errno": 0, "randsk": randsk})),
        )
        .expect(1)
        .mount(server)
        .await;
}

/// The read half of a protected-share test: metadata and a one-file root listing.
async fn mount_share_read(server: &wiremock::MockServer) {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, ResponseTemplate};
    Mock::given(method("GET"))
        .and(path("/api/shorturlinfo"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "errno": 0, "title": "locked", "fcount": 1
        })))
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path("/share/list"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "errno": 0,
            "list": [{"fs_id": 1, "server_filename": "f.bin", "path": "/f.bin", "size": 3, "isdir": 0}]
        })))
        .mount(server)
        .await;
}

// The unlock comes before the first read, on the anonymous session, and its ticket rides
// every later request: the surl is the `share/list` spelling (no leading 1), the form pwd is
// trimmed, and the explicit BDCLND seed (urlencoded randsk) replaced the jar-absorbed value.
#[tokio::test]
async fn a_protected_share_verifies_before_it_lists() {
    use wiremock::MockServer;

    let server = MockServer::start().await;
    mount_verify(&server, "sk+/=").await;
    mount_share_read(&server).await;

    let paths = sandbox("verify-ok");
    let ops = mocked_ops(&server, &paths).await;
    // The embedded pwd arrives padded: the form body must carry it trimmed.
    let info = ops
        .share_ls_with_password(
            "https://1024terabox.com/s/1AbCdEf?pwd=%20ab12%20",
            None,
            20,
            1,
            80,
        )
        .await
        .expect("protected share listed");
    assert_eq!(info.entries.len(), 1);

    let requests = server.received_requests().await.expect("requests");
    let position = |at: &str| requests.iter().position(|r| r.url.path() == at).expect(at);
    assert!(position("/share/verify") < position("/api/shorturlinfo"));

    let verify = &requests[position("/share/verify")];
    assert!(
        verify
            .url
            .query_pairs()
            .any(|(k, v)| k == "surl" && v == "AbCdEf"),
        "verify wants the code without its leading 1: {}",
        verify.url
    );
    for (key, value) in [
        ("app_id", "250528"),
        ("channel", "dubox"),
        ("web", "1"),
        ("clienttype", "0"),
    ] {
        assert!(
            verify
                .url
                .query_pairs()
                .any(|(k, v)| k == key && v == value),
            "{key} missing on {}",
            verify.url
        );
    }
    assert_eq!(
        form_fields(&verify.body).get("pwd").map(String::as_str),
        Some("ab12")
    );
    let anonymous = verify
        .headers
        .get("cookie")
        .map(|v| v.to_str().expect("cookie text"))
        .unwrap_or("");
    assert!(
        !anonymous.contains("ndus"),
        "verify runs anonymous, before any account session loads"
    );

    // The ticket rides the reads, and the anonymous browserid is still there.
    for at in ["/api/shorturlinfo", "/share/list"] {
        let cookie = requests[position(at)]
            .headers
            .get("cookie")
            .expect("cookie header")
            .to_str()
            .expect("cookie text");
        assert!(cookie.contains("BDCLND=sk%2B%2F%3D"), "{at}: {cookie}");
        assert!(cookie.contains("browserid="), "{at}: {cookie}");
    }
    cleanup(&paths);
}

// Both wrong-password spellings the evidence documents (-12 and -9) name themselves, with
// the hint pointing at the flag that fixes it — and the refusal stops the run before any
// metadata or listing ask.
#[tokio::test]
async fn a_wrong_share_password_names_itself() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    for errno in [-12, -9] {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/share/verify"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"errno": errno})),
            )
            .mount(&server)
            .await;
        let paths = sandbox(&format!("verify-wrong{errno}"));
        let ops = mocked_ops(&server, &paths).await;
        let error = ops
            .share_ls_with_password(
                "https://1024terabox.com/s/1AbCdEf?pwd=ab12",
                None,
                20,
                1,
                80,
            )
            .await
            .unwrap_err();
        assert_eq!(error.kind(), "SharePasswordWrong", "errno {errno}");
        assert!(error.hint().expect("hint").contains("--password"));
        assert_eq!(server.received_requests().await.expect("requests").len(), 1);
        cleanup(&paths);
    }
}

// A protected share opened without a password is refused by `shorturlinfo` itself (`errno -9`),
// before any verify could run. It must name the missing password, not surface as an
// unmapped server response.
#[tokio::test]
async fn a_protected_share_without_a_password_asks_for_one() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/shorturlinfo"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"errno": -9})))
        .mount(&server)
        .await;
    let paths = sandbox("protected-no-pwd");
    let ops = mocked_ops(&server, &paths).await;
    let error = ops
        .share_ls_with_password("https://1024terabox.com/s/1AbCdEf", None, 20, 1, 80)
        .await
        .unwrap_err();
    assert_eq!(error.kind(), "SharePasswordWrong");
    cleanup(&paths);
}

// The image challenge on verify is reported, not answered: v1 has no headless route into
// `api/getcaptcha?prod=shareverify`, so the run stops at the one call — never a captcha
// fetch, never a retry loop.
#[tokio::test]
async fn an_image_challenge_on_verify_stops_the_run() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/share/verify"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"errno": -62})))
        .mount(&server)
        .await;
    let paths = sandbox("verify-challenge");
    let ops = mocked_ops(&server, &paths).await;
    let error = ops
        .share_ls_with_password(
            "https://1024terabox.com/s/1AbCdEf?pwd=ab12",
            None,
            20,
            1,
            80,
        )
        .await
        .unwrap_err();
    assert_eq!(error.kind(), "ChallengeUnresolvable");
    assert_eq!(server.received_requests().await.expect("requests").len(), 1);
    cleanup(&paths);
}

// A caller-supplied password beats the link's embedded one on the wire, not just in the
// parsed ref: the form body carries the flag's value, not the stale `?pwd=`.
#[tokio::test]
async fn a_callers_password_overrides_the_embedded_one() {
    use wiremock::MockServer;

    let server = MockServer::start().await;
    mount_verify(&server, "SK").await;
    mount_share_read(&server).await;
    let paths = sandbox("verify-override");
    let ops = mocked_ops(&server, &paths).await;
    ops.share_ls_with_password(
        "https://1024terabox.com/s/1AbCdEf?pwd=old1",
        Some("new2"),
        20,
        1,
        80,
    )
    .await
    .expect("listed with the caller's password");
    let verify = the_request(&server, "/share/verify").await.expect("verify");
    assert_eq!(
        form_fields(&verify.body).get("pwd").map(String::as_str),
        Some("new2")
    );
    cleanup(&paths);
}

// An open link costs no verify call: the unlock is only for a password actually present.
#[tokio::test]
async fn an_open_share_never_verifies() {
    use wiremock::MockServer;

    let server = MockServer::start().await;
    mount_share_read(&server).await;
    let paths = sandbox("verify-open");
    let ops = mocked_ops(&server, &paths).await;
    let info = ops
        .share_ls("https://1024terabox.com/s/1AbCdEf", 20, 1, 80)
        .await
        .expect("open share listed");
    assert_eq!(info.entries.len(), 1);
    assert!(the_request(&server, "/share/verify").await.is_none());
    cleanup(&paths);
}

// The verify runs on the anonymous session; `use_session` merge-seeds the account's cookies
// into the same jar afterwards, so the unlock ticket and the session ride the authenticated
// calls together.
#[tokio::test]
async fn the_verify_ticket_survives_the_account_switch() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    mount_share_chain(&server, 1).await;
    mount_verify(&server, "sk+/=").await;
    // The direct route is open: one dlink, so the run never touches the save fallback.
    Mock::given(method("POST"))
        .and(path("/share/download"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "errno": 0, "dlink": format!("{}/dl/f", server.uri())
        })))
        .with_priority(1)
        .expect(1)
        .mount(&server)
        .await;

    let paths = sandbox("verify-switch");
    let ops = mocked_ops(&server, &paths).await;
    let fetch = Fetch {
        to: Some(paths.state_dir.join("out")),
        ..Default::default()
    };
    let report = ops
        .get_share_with_password(
            Some("work"),
            "https://1024terabox.com/s/1AbCdEf?pwd=ab12",
            None,
            &fetch,
            &crate::progress::silent(),
            &tokio_util::sync::CancellationToken::new(),
        )
        .await
        .expect("protected share pulled");
    assert_eq!(report.files.len(), 1);

    let verify = the_request(&server, "/share/verify").await.expect("verify");
    let anonymous = verify
        .headers
        .get("cookie")
        .map(|v| v.to_str().expect("cookie text"))
        .unwrap_or("");
    assert!(
        !anonymous.contains("ndus"),
        "verify runs before the account session loads"
    );
    let download = the_request(&server, "/share/download")
        .await
        .expect("download");
    let cookie = download
        .headers
        .get("cookie")
        .expect("cookie header")
        .to_str()
        .expect("cookie text");
    assert!(
        cookie.contains("ndus=TOKEN"),
        "the account session: {cookie}"
    );
    assert!(
        cookie.contains("BDCLND=sk%2B%2F%3D"),
        "the unlock ticket: {cookie}"
    );
    cleanup(&paths);
}

// ---------------------------------------------------------------- the drive push

/// A local tree under a temp dir, so the folder rules are tested against a real filesystem
/// rather than a mock of one.
fn local_tree(tag: &str, files: &[(&str, &[u8])]) -> std::path::PathBuf {
    let root = std::env::temp_dir().join(format!("terabox-put-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    for (relative, bytes) in files {
        let path = root.join(relative);
        std::fs::create_dir_all(path.parent().expect("a folder")).expect("mkdir");
        std::fs::write(path, bytes).expect("write");
    }
    root
}

/// A mock drive that remembers what it committed.
///
/// The state is the point. The collision probe and the engine's verification read hit the same
/// `GET /api/filemetas` with the same query shape — before the push the path must not be there,
/// after the commit it must be — and no static response can be true for both moments. The
/// responder also lies like the production service where the service lies: the commit answers
/// `size: 0` for a file, and the upload host comes back as a `servers` list.
#[derive(Clone, Default)]
struct Drive {
    filed: std::sync::Arc<std::sync::Mutex<std::collections::BTreeMap<String, (u64, bool)>>>,
}

impl Drive {
    /// The drive already holds this path — what a collision test needs to declare.
    fn file(&self, path: &str, size: u64) {
        self.filed
            .lock()
            .expect("drive")
            .insert(path.to_string(), (size, false));
    }

    /// The drive already holds this folder — what a re-run must declare so the mkdir probe
    /// can walk past it instead of stamping a timestamped twin beside it.
    fn dir(&self, path: &str) {
        self.filed
            .lock()
            .expect("drive")
            .insert(path.to_string(), (0, true));
    }
}

impl wiremock::Respond for Drive {
    fn respond(&self, request: &wiremock::Request) -> wiremock::ResponseTemplate {
        use serde_json::json;
        let param = |name: &str| {
            request
                .url
                .query_pairs()
                .find(|(k, _)| k == name)
                .map(|(_, v)| v.to_string())
        };
        match request.url.path() {
            // A folder listing of what the drive holds: the push's staged probe reads
            // existence from here, so the fixture must answer it like the service does —
            // every child of the requested dir, the absent ones simply not present.
            "/api/list" => {
                let dir = param("dir").unwrap_or_else(|| "/".to_string());
                let start: usize = param("start").and_then(|s| s.parse().ok()).unwrap_or(0);
                let limit: usize = param("limit").and_then(|s| s.parse().ok()).unwrap_or(200);
                let filed = self.filed.lock().expect("drive");
                let mut children: Vec<&String> = filed
                    .keys()
                    .filter(|p| {
                        let parent = p
                            .rsplit_once('/')
                            .map(|(parent, _)| if parent.is_empty() { "/" } else { parent })
                            .unwrap_or("/");
                        parent == dir
                    })
                    .collect();
                children.sort();
                let list: Vec<serde_json::Value> = children[start.min(children.len())..]
                    .iter()
                    .take(limit)
                    .map(|p| {
                        let (size, is_dir) = filed[*p];
                        let name = p.rsplit('/').next().unwrap_or(p.as_str()).to_string();
                        json!({"server_filename": name, "path": p, "isdir": if is_dir { 1 } else { 0 }, "size": size})
                    })
                    .collect();
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(json!({"errno": 0, "list": list}))
            }
            "/api/filemetas" => {
                let targets: Vec<String> = param("target")
                    .and_then(|t| serde_json::from_str(&t).ok())
                    .unwrap_or_default();
                let filed = self.filed.lock().expect("drive");
                let info: Vec<serde_json::Value> = targets
                    .iter()
                    .map(|p| match filed.get(p) {
                        Some((size, dir)) => {
                            json!({"path": p, "isdir": if *dir { 1 } else { 0 }, "size": size})
                        }
                        None => json!({"path": p, "errno": -9}),
                    })
                    .collect();
                let any = targets.iter().any(|p| filed.contains_key(p));
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(json!({"errno": if any { 0 } else { 12 }, "info": info}))
            }
            // Opens the upload and issues its id; names no blocks, so the engine sends them all.
            "/api/precreate" => wiremock::ResponseTemplate::new(200)
                .set_body_json(json!({"errno": 0, "return_type": 1, "uploadid": "OPS-U"})),
            "/rest/2.0/pcs/superfile2" => wiremock::ResponseTemplate::new(200)
                .set_body_json(json!({"errno": 0, "md5": "f".repeat(32)})),
            // `locateupload`: the upload host is the mock itself, rebuilt from the request's
            // own Host header so blocks keep arriving at this server.
            "/rest/2.0/pcs/file" => {
                let host = request
                    .headers
                    .get("host")
                    .and_then(|h| h.to_str().ok())
                    .unwrap_or("127.0.0.1")
                    .to_string();
                wiremock::ResponseTemplate::new(200).set_body_json(json!({
                    "errno": 0,
                    "servers": [{"server": format!("http://{host}")}],
                }))
            }
            "/api/create" => {
                let body: Vec<(String, String)> = url::form_urlencoded::parse(&request.body)
                    .into_owned()
                    .collect();
                let form =
                    |name: &str| body.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone());
                // Both the folder create and the file commit arrive here with `a=commit` on
                // the query — the live verb is the form: `isdir=1` is the folder. A drive
                // that keyed on the query would file every folder as a zero-byte file.
                if form("isdir").as_deref() == Some("1") {
                    // The folder exists from this moment: a later probe of the same path must
                    // answer it, or a test of a re-run could not tell a twin from the original.
                    if let Some(p) = form("path") {
                        self.filed.lock().expect("drive").insert(p, (0, true));
                    }
                    return wiremock::ResponseTemplate::new(200)
                        .set_body_json(json!({"errno": 0, "fs_id": 2, "isdir": 1}));
                }
                if let (Some(p), Some(Ok(size))) =
                    (form("path"), form("size").map(|s| s.parse::<u64>()))
                {
                    // From this moment the listing answers for this path: the engine's
                    // verification read finds exactly what this commit filed.
                    self.filed.lock().expect("drive").insert(p, (size, false));
                }
                // The live commit answers `size: 0` for a file whatever it filed; the fixture
                // lies like the service, which is why the engine re-reads the listing.
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(json!({"errno": 0, "fs_id": 42, "size": 0}))
            }
            other => {
                wiremock::ResponseTemplate::new(404).set_body_string(format!("unmocked: {other}"))
            }
        }
    }
}

/// Mount the whole drive surface a push traverses, and hand back the state so a test can
/// declare what the drive already holds.
async fn mount_drive(server: &wiremock::MockServer) -> Drive {
    let drive = Drive::default();
    for (m, at) in [
        ("GET", "/api/filemetas"),
        ("GET", "/api/list"),
        ("POST", "/api/precreate"),
        ("POST", "/rest/2.0/pcs/superfile2"),
        ("GET", "/rest/2.0/pcs/file"),
        ("POST", "/api/create"),
    ] {
        wiremock::Mock::given(wiremock::matchers::method(m))
            .and(wiremock::matchers::path(at))
            .respond_with(drive.clone())
            .mount(server)
            .await;
    }
    drive
}

/// Requests to `path`, in arrival order, that carry `key=value` wherever it lives on that
/// call — query for a multipart write, urlencoded form for a commit.
async fn field_seen(server: &wiremock::MockServer, at: &str, key: &str) -> Vec<String> {
    server
        .received_requests()
        .await
        .expect("requests")
        .iter()
        .filter(|r| r.url.path() == at)
        .map(|r| {
            if let Some((_, value)) = r.url.query_pairs().find(|(k, _)| k == key) {
                return value.into_owned();
            }
            url::form_urlencoded::parse(&r.body)
                .find(|(k, _)| k == key)
                .map(|(_, v)| v.into_owned())
                .unwrap_or_default()
        })
        .collect()
}

#[test]
fn a_tree_keeps_its_shape_under_the_folder_it_was_given() {
    let root = local_tree(
        "shape",
        &[
            ("in/a.txt", b"hello".as_slice()),
            ("in/raw/b.jpg", b"x".as_slice()),
        ],
    );
    let source = root.join("in");

    let put = Put {
        to: Some("docs".to_string()),
        recursive: true,
        ..Default::default()
    };
    let plan = plan_put(&[source], &put, "/docs").expect("planned");
    let targets: Vec<&str> = plan.jobs.iter().map(|j| j.target.as_str()).collect();
    // A directory source becomes a directory of its own, so a push cannot scatter a tree's
    // files loose among the user's own folders.
    assert!(targets.contains(&"/docs/in/a.txt"), "{targets:?}");
    assert!(targets.contains(&"/docs/in/raw/b.jpg"), "{targets:?}");
    // A single file keeps its own name and goes where it was pointed.
    assert_eq!(
        plan.jobs
            .iter()
            .find(|j| j.target.ends_with("b.jpg"))
            .unwrap()
            .size,
        1
    );
    // Every folder in the tree is created, and no folder is asked for before its parent:
    // segment count is the depth, so the list has to be non-decreasing.
    assert!(
        plan.folders.contains(&"/docs/in".to_string()),
        "{:?}",
        plan.folders
    );
    assert!(
        plan.folders.contains(&"/docs/in/raw".to_string()),
        "{:?}",
        plan.folders
    );
    assert!(
        plan.folders
            .windows(2)
            .all(|w| w[0].split('/').count() <= w[1].split('/').count()),
        "folders are not shallowest-first: {:?}",
        plan.folders
    );
    // One directory source is a folder's worth of files even when it holds only two, because
    // that is what the report has to say about it.
    assert!(plan.folder, "a directory source is a folder");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn the_root_joins_without_doubling_its_slash() {
    // `//a.txt` is the bug this exists to prevent: the drive matches it against nothing, so a
    // collision check finds no collision and the file lands somewhere unspecified.
    assert_eq!(drive_join("/", "a.txt"), "/a.txt");
    assert_eq!(drive_join("/docs", "a.txt"), "/docs/a.txt");
}

#[test]
fn a_push_into_the_root_names_the_root_and_nothing_else() {
    let root = local_tree("shape-root", &[("in/a.txt", b"hello".as_slice())]);
    let plan = plan_put(
        &[root.join("in")],
        &Put {
            recursive: true,
            ..Default::default()
        },
        "/",
    )
    .expect("planned");
    assert_eq!(plan.jobs[0].target, "/in/a.txt", "{:?}", plan.jobs[0]);
    assert_eq!(plan.folders, ["/in".to_string()]);
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn a_folder_source_is_refused_before_anything_is_read() {
    let paths = sandbox("put-dir-guard");
    let server = wiremock::MockServer::start().await;
    mount_drive(&server).await;
    let ops = mocked_ops(&server, &paths).await;
    let root = local_tree("dirguard", &[("in/a.txt", b"hello".as_slice())]);

    let error = ops
        .put(
            None,
            &[root.join("in")],
            &Put {
                to: Some("/docs".to_string()),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
    assert_eq!(error.kind(), "NeedsRecursive");
    // Refusing a folder the caller did not opt into costs nothing on the wire.
    assert!(server.received_requests().await.unwrap().is_empty());
    let _ = std::fs::remove_dir_all(&root);
    cleanup(&paths);
}

#[tokio::test]
async fn a_collision_is_refused_before_any_byte_moves() {
    let paths = sandbox("put-collide");
    let server = wiremock::MockServer::start().await;
    let drive = mount_drive(&server).await;
    // The drive already holds the target with *different* bytes — a different length is the
    // whole proof there is, since the service's recorded digest describes neither. A name
    // held by the very same length is not a collision but a resume (see
    // `a_single_file_the_drive_already_holds_is_skipped_not_refused`).
    drive.file("/a.txt", 42);

    let ops = mocked_ops(&server, &paths).await;
    let root = local_tree("collide", &[("a.txt", b"hello".as_slice())]);
    let error = ops
        .put(None, &[root.join("a.txt")], &Put::default())
        .await
        .unwrap_err();
    assert_eq!(error.kind(), "TargetExists", "refused by name: {error}");
    assert!(error.to_string().contains("/a.txt"), "{error}");
    let seen = server.received_requests().await.unwrap();
    assert!(
        seen.iter()
            .all(|r| r.url.path() != "/rest/2.0/pcs/superfile2"),
        "a refused upload must not send bytes"
    );
    assert!(
        seen.iter().all(|r| r.url.path() != "/api/precreate"),
        "and must not even open an upload"
    );
    let _ = std::fs::remove_dir_all(&root);
    cleanup(&paths);
}

#[tokio::test]
async fn a_single_file_the_drive_already_holds_is_skipped_not_refused() {
    let paths = sandbox("put-skip-one");
    let server = wiremock::MockServer::start().await;
    let drive = mount_drive(&server).await;
    // Same name, same length: the drive holds exactly what this run would have sent, so the
    // re-run reports it as done instead of opening an upload that could only duplicate it.
    drive.file("/a.txt", 5);

    let ops = mocked_ops(&server, &paths).await;
    let root = local_tree("skip-one", &[("a.txt", b"hello".as_slice())]);
    let report = ops
        .put(None, &[root.join("a.txt")], &Put::default())
        .await
        .expect("re-run of a finished push");
    assert_eq!(report.skipped, vec!["/a.txt".to_string()]);
    assert!(report.files.is_empty() && report.failures.is_empty());
    assert!(report.complete());
    let seen = server.received_requests().await.unwrap();
    assert!(
        seen.iter().all(|r| r.url.path() != "/api/precreate"),
        "a skipped file opens no upload"
    );
    let _ = std::fs::remove_dir_all(&root);
    cleanup(&paths);
}

#[tokio::test]
async fn a_destination_that_names_an_existing_file_is_refused() {
    let paths = sandbox("put-dest-file");
    let server = wiremock::MockServer::start().await;
    let drive = mount_drive(&server).await;
    // `--to` a path that is a file, not a folder: the destination can never be made, and
    // saying so before the first request beats an errno trail at commit time.
    drive.file("/docs", 9);

    let ops = mocked_ops(&server, &paths).await;
    let root = local_tree("destfile", &[("a.txt", b"hello".as_slice())]);
    let error = ops
        .put(
            None,
            &[root.join("a.txt")],
            &Put {
                to: Some("/docs".to_string()),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
    assert_eq!(error.kind(), "TargetExists");
    assert!(error.to_string().contains("is a file"), "{error}");
    let _ = std::fs::remove_dir_all(&root);
    cleanup(&paths);
}

#[tokio::test]
async fn force_asks_the_server_to_replace_rather_than_refusing() {
    let paths = sandbox("put-force");
    let server = wiremock::MockServer::start().await;
    mount_drive(&server).await;
    let ops = mocked_ops(&server, &paths).await;
    let root = local_tree("force", &[("a.txt", b"hello".as_slice())]);

    let report = ops
        .put(
            None,
            &[root.join("a.txt")],
            &Put {
                force: true,
                ..Default::default()
            },
        )
        .await
        .expect("forced push");
    assert_eq!(report.files.len(), 1);
    assert!(
        report.complete(),
        "{:?}",
        report
            .failures
            .iter()
            .map(|f| format!("{}: {}", f.path, f.reason))
            .collect::<Vec<_>>()
    );
    // `--force` skips the collision probe and names the replace on the wire instead of
    // deleting anything first: the old file survives until the new bytes are accepted. The
    // live drive accepts `ondup=overwrite` and ignores it — renaming the arrival — so what
    // this asserts is that the client asked rather than destroyed. See `renamed` on the
    // outcome, which is where the drive's actual decision surfaces.
    assert_eq!(
        field_seen(&server, "/api/precreate", "ondup").await,
        ["overwrite".to_string()]
    );
    let _ = std::fs::remove_dir_all(&root);
    cleanup(&paths);
}

#[tokio::test]
async fn a_missing_destination_is_made_before_anything_is_sent() {
    let paths = sandbox("put-mkdir");
    let server = wiremock::MockServer::start().await;
    mount_drive(&server).await;
    let ops = mocked_ops(&server, &paths).await;
    let root = local_tree(
        "mkdir",
        &[
            ("in/a.txt", b"hello".as_slice()),
            ("in/raw/b.jpg", b"x".as_slice()),
        ],
    );

    let report = ops
        .put(
            None,
            &[root.join("in")],
            &Put {
                to: Some("/docs".to_string()),
                recursive: true,
                ..Default::default()
            },
        )
        .await
        .expect("push");
    assert!(report.complete(), "a clean tree lost nothing: {report:?}");

    let order = server.received_requests().await.unwrap();
    // `api/create` serves two calls in this protocol — the folder mkdir and the file commit —
    // both with `a=commit` on the query, told apart by `isdir=1` in the form. Reading them as
    // one endpoint would hide the order this test exists to pin down.
    let is_mkdir = |r: &wiremock::Request| {
        r.url.path() == "/api/create"
            && url::form_urlencoded::parse(&r.body).any(|(k, v)| k == "isdir" && v == "1")
    };
    let made: Vec<String> = order
        .iter()
        .filter(|r| is_mkdir(r))
        .map(|r| {
            url::form_urlencoded::parse(&r.body)
                .find(|(k, _)| k == "path")
                .map(|(_, v)| v.into_owned())
                .unwrap_or_default()
        })
        .collect();
    assert!(made.contains(&"/docs/in".to_string()), "{:?}", made);
    assert!(made.contains(&"/docs/in/raw".to_string()), "{:?}", made);
    // Created before the file requests, not instead of them: a folder the drive never heard of
    // answers a bare `errno 2` at the end of an upload, when every block has already been paid
    // for twice.
    let at = |pred: &dyn Fn(&wiremock::Request) -> bool| {
        order.iter().position(pred).unwrap_or(usize::MAX)
    };
    let first_mkdir = at(&|r: &wiremock::Request| is_mkdir(r));
    let first_send = at(&|r: &wiremock::Request| r.url.path() == "/api/precreate");
    assert!(
        first_mkdir < first_send,
        "folders created at {first_mkdir}, uploads opened at {first_send}"
    );
    let _ = std::fs::remove_dir_all(&root);
    cleanup(&paths);
}

#[tokio::test]
async fn a_folder_upload_names_the_files_it_lost_and_delivers_the_rest() {
    let paths = sandbox("put-partial");
    let server = wiremock::MockServer::start().await;
    // One of the two names is occupied by different bytes — the drive holds a file of that
    // path with a different length. The collision probe matches the occupancy to that file
    // alone (and a same-length name is a resume's skip, not a loss — see the re-run test),
    // and the other file's verification read still finds its own fresh entry after commit.
    let drive = mount_drive(&server).await;
    drive.file("/docs/in/a.txt", 42);

    let ops = mocked_ops(&server, &paths).await;
    let root = local_tree(
        "partial",
        &[
            ("in/a.txt", b"hello".as_slice()),
            ("in/b.txt", b"world".as_slice()),
        ],
    );

    let report = ops
        .put(
            None,
            &[root.join("in")],
            &Put {
                to: Some("/docs".to_string()),
                recursive: true,
                ..Default::default()
            },
        )
        .await
        .expect("push");
    assert_eq!(report.kind, Kind::Folder);
    assert_eq!(
        report.files.len(),
        1,
        "the file that was free still went up"
    );
    assert_eq!(report.files[0].target, "/docs/in/b.txt");
    assert_eq!(
        report.failures.len(),
        1,
        "and the one that was not is named"
    );
    assert_eq!(report.failures[0].path, "/docs/in/a.txt");
    assert!(
        report.failures[0]
            .reason
            .contains("different bytes; pass --force"),
        "the reason says what to do next: {}",
        report.failures[0].reason
    );
    assert!(!report.complete());
    let _ = std::fs::remove_dir_all(&root);
    cleanup(&paths);
}

/// A folder push stopped while the second file's row was opening: the first file's commit
/// stands, the open row retires as `Cancelled`, and the stopped file sends no block and asks
/// for no commit. The reporter triggers on the second `Started` — the row is provably open,
/// and the engine's between-blocks check stops the push before its first block. Which local
/// file the walk names first is the filesystem's to decide, so the assertions name counts.
#[tokio::test]
async fn a_cancelled_folder_push_retires_the_open_row_and_sends_nothing_more() {
    use crate::progress::{Event, Reporter};
    let paths = sandbox("put-cancel-drain");
    let server = wiremock::MockServer::start().await;
    mount_drive(&server).await;
    let ops = mocked_ops(&server, &paths).await;
    let root = local_tree(
        "cancel-drain",
        &[
            ("in/a.txt", b"hello".as_slice()),
            ("in/b.txt", b"world".as_slice()),
        ],
    );
    let cancel = tokio_util::sync::CancellationToken::new();
    let stop = cancel.clone();
    let events = std::sync::Arc::new(std::sync::Mutex::new(Vec::<Event>::new()));
    let seen = std::sync::Arc::clone(&events);
    let reporter: Reporter = std::sync::Arc::new(move |event| {
        if matches!(event, Event::Started { id: 2, .. }) {
            stop.cancel();
        }
        seen.lock().expect("events").push(event);
    });
    let error = ops
        .put_with_progress(
            None,
            &[root.join("in")],
            &Put {
                to: Some("/docs".to_string()),
                recursive: true,
                concurrency: 1,
                ..Default::default()
            },
            &reporter,
            &cancel,
        )
        .await
        .expect_err("the run was stopped mid-drain");
    assert!(matches!(error, TeraBoxError::Cancelled), "got {error:?}");

    // Exactly one file committed — the one that finished before the stop — and every block
    // that went up belongs to it. The mkdir creates are folder paths, not files.
    let creates = field_seen(&server, "/api/create", "path").await;
    let committed: Vec<_> = creates.iter().filter(|p| p.ends_with(".txt")).collect();
    assert_eq!(committed.len(), 1, "one file committed: {creates:?}");
    let blocks = field_seen(&server, "/rest/2.0/pcs/superfile2", "path").await;
    assert!(
        !blocks.is_empty() && blocks.iter().all(|p| p == committed[0]),
        "only the finished file sent blocks: {blocks:?}"
    );

    let events = events.lock().expect("events");
    assert!(
        events
            .iter()
            .any(|e| matches!(e, Event::Uploaded { id: 1, .. })),
        "the finished file retired normally: {events:?}"
    );
    let cancelled: Vec<_> = events
        .iter()
        .filter(|e| matches!(e, Event::Cancelled { .. }))
        .collect();
    assert_eq!(
        cancelled.len(),
        1,
        "exactly the open row retires: {events:?}"
    );
    assert!(
        matches!(cancelled[0], Event::Cancelled { id: Some(2) }),
        "the row `Started` opened is the one retired: {events:?}"
    );
    assert!(
        !events.iter().any(|e| matches!(e, Event::Failed { .. })),
        "a cancelled run reports no failures: {events:?}"
    );
    assert!(
        !events.iter().any(|e| matches!(e, Event::Done)),
        "the totals were never finalized: {events:?}"
    );
    let _ = std::fs::remove_dir_all(&root);
    cleanup(&paths);
}

#[tokio::test]
async fn a_resumed_push_skips_what_the_drive_already_holds() {
    let paths = sandbox("put-resume");
    let server = wiremock::MockServer::start().await;
    let drive = mount_drive(&server).await;
    // The earlier run delivered a.txt whole (same name, same length) and died before b.txt,
    // and made the folders on the way.
    drive.dir("/docs");
    drive.dir("/docs/in");
    drive.file("/docs/in/a.txt", 5);

    let ops = mocked_ops(&server, &paths).await;
    let root = local_tree(
        "resume",
        &[
            ("in/a.txt", b"hello".as_slice()),
            ("in/b.txt", b"world".as_slice()),
        ],
    );
    let report = ops
        .put(
            None,
            &[root.join("in")],
            &Put {
                to: Some("/docs".to_string()),
                recursive: true,
                ..Default::default()
            },
        )
        .await
        .expect("resumed push");
    assert_eq!(report.skipped, vec!["/docs/in/a.txt".to_string()]);
    assert_eq!(report.files.len(), 1, "only the unfinished file moved");
    assert!(
        report.failures.is_empty(),
        "a done file is not a loss: {:?}",
        report.failures
    );
    assert!(report.complete(), "a re-run that loses nothing exits clean");

    // The skipped file cost no upload traffic — the resume is cheap, not merely quiet.
    let seen = server.received_requests().await.unwrap();
    let opened: Vec<String> = seen
        .iter()
        .filter(|r| r.url.path() == "/api/precreate")
        .map(|r| {
            String::from_utf8_lossy(&r.body)
                .split("path=")
                .nth(1)
                .unwrap_or_default()
                .split('&')
                .next()
                .unwrap_or_default()
                .to_string()
        })
        .collect();
    assert!(
        !opened.iter().any(|p| p.contains("a.txt")),
        "a skipped file opened no upload: {opened:?}"
    );

    // And the folders the earlier run made were not created again: `api/create` asked for an
    // existing path stamps a timestamped twin, so a re-run must probe its way past them.
    let mkdirs: Vec<String> = seen
        .iter()
        .filter(|r| {
            r.url.path() == "/api/create"
                && url::form_urlencoded::parse(&r.body).any(|(k, v)| k == "isdir" && v == "1")
        })
        .map(|r| {
            url::form_urlencoded::parse(&r.body)
                .find(|(k, _)| k == "path")
                .map(|(_, v)| v.into_owned())
                .unwrap_or_default()
        })
        .collect();
    assert!(
        mkdirs.is_empty(),
        "no folder was created over an existing one: {mkdirs:?}"
    );
    let _ = std::fs::remove_dir_all(&root);
    cleanup(&paths);
}

#[tokio::test]
async fn a_drive_with_no_room_refuses_before_making_anything() {
    let paths = sandbox("put-quota");
    let server = wiremock::MockServer::start().await;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, ResponseTemplate};
    Mock::given(method("GET"))
        .and(path("/api/quota"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"errno": 0,
                 "used": 99, "total": 100})),
        )
        .mount(&server)
        .await;
    mount_drive(&server).await;

    let ops = mocked_ops(&server, &paths).await;
    let root = local_tree("quota", &[("a.txt", b"hello".as_slice())]);
    let error = ops
        .put(None, &[root.join("a.txt")], &Put::default())
        .await
        .unwrap_err();
    assert_eq!(error.kind(), "QuotaExceeded");
    let seen = server.received_requests().await.unwrap();
    assert!(
        seen.iter().all(|r| { r.url.path() != "/api/create" }
            || !url::form_urlencoded::parse(&r.body).any(|(k, v)| k == "isdir" && v == "1")),
        "a drive with no room must not be reorganised first"
    );
    assert!(
        seen.iter().all(|r| r.url.path() != "/api/precreate"),
        "and no upload is even opened"
    );
    let _ = std::fs::remove_dir_all(&root);
    cleanup(&paths);
}

#[tokio::test]
async fn an_omitted_destination_is_the_root_and_says_so_in_the_report() {
    let paths = sandbox("put-root");
    let server = wiremock::MockServer::start().await;
    mount_drive(&server).await;
    let ops = mocked_ops(&server, &paths).await;
    let root = local_tree("rootdefault", &[("a.txt", b"hello".as_slice())]);

    let report = ops
        .put(None, &[root.join("a.txt")], &Put::default())
        .await
        .expect("push");
    // The default is the drive root by definition rather than by inference from the profile,
    // and the report carries it so no face has to guess where the file went.
    assert_eq!(report.dir, "/");
    assert_eq!(report.files[0].target, "/a.txt");
    assert_eq!(report.kind, Kind::File);
    // A root destination has no folder to make — and a folder call is the one whose form says
    // `isdir=1`; the file commit hits the same endpoint and must.
    let seen = server.received_requests().await.unwrap();
    assert!(
        seen.iter().all(|r| { r.url.path() != "/api/create" }
            || !url::form_urlencoded::parse(&r.body).any(|(k, v)| k == "isdir" && v == "1")),
        "the root already exists"
    );
    let _ = std::fs::remove_dir_all(&root);
    cleanup(&paths);
}

/// The direct share route over a mocked chain whose `share/download` answers *slowly*: one mint
/// per file, each held up by `mint`, with the instant of every arrival recorded.
///
/// The arrivals are the measurement. Minting serialised behind the puller's demand spaces them by
/// a full round trip, which is what let a many-small-file share drain its download slots and run
/// at one file at a time; minting ahead issues a burst, so the first arrivals land nearly
/// together however slow each individual answer is.
async fn mount_slow_share(
    server: &wiremock::MockServer,
    file_count: usize,
    mint: std::time::Duration,
    arrivals: std::sync::Arc<std::sync::Mutex<Vec<std::time::Instant>>>,
) {
    use wiremock::matchers::{method, path, path_regex};
    use wiremock::{Mock, ResponseTemplate};

    Mock::given(method("GET"))
        .and(path("/api/shorturlinfo"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "errno": 0, "title": "bulk", "fcount": file_count,
            "sign": "SIGN", "timestamp": 1_700_000_000
        })))
        .mount(server)
        .await;
    let list: Vec<serde_json::Value> = (0..file_count)
        .map(|i| {
            serde_json::json!({
                "fs_id": 1000 + i as u64,
                "server_filename": format!("f{i:03}.bin"),
                "path": format!("/f{i:03}.bin"),
                "size": 3,
                "isdir": 0
            })
        })
        .collect();
    Mock::given(method("GET"))
        .and(path("/share/list"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "errno": 0, "share_id": "77", "uk": "88", "list": list
        })))
        .mount(server)
        .await;
    let uri = server.uri();
    Mock::given(method("POST"))
        .and(path("/share/download"))
        .respond_with(move |_: &wiremock::Request| {
            arrivals
                .lock()
                .expect("arrivals")
                .push(std::time::Instant::now());
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({
                    "errno": 0,
                    "dlink": format!("{uri}/dl/f"),
                    "size": 3
                }))
                .set_delay(mint)
        })
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path_regex("^/dl/"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(b"abc".to_vec()))
        .mount(server)
        .await;
}

// The throughput ceiling of a free account is per file, so `--concurrency` across files is the
// only lever the client has — and it is worthless if the queue feeding those slots is filled one
// serialised round trip at a time. Regression test for a share pull whose links resolved only
// when a download slot freed, which collapsed a folder of small files into a single stream.
#[tokio::test]
async fn share_links_mint_ahead_of_demand_instead_of_one_at_a_time() {
    use std::sync::Arc;
    let mint = std::time::Duration::from_millis(150);
    let files = 12usize;
    let server = wiremock::MockServer::start().await;
    let arrivals = Arc::new(std::sync::Mutex::new(Vec::<std::time::Instant>::new()));
    mount_slow_share(&server, files, mint, Arc::clone(&arrivals)).await;

    let paths = sandbox("mint-ahead");
    let ops = mocked_ops(&server, &paths).await;
    let fetch = Fetch {
        to: Some(paths.state_dir.join("out")),
        recursive: true,
        concurrency: 4,
        ..Default::default()
    };
    let report = ops
        .get_share(
            None,
            "https://1024terabox.com/s/1AbCdEf",
            &fetch,
            &crate::progress::silent(),
        )
        .await
        .expect("the direct route answers on this dressing");
    assert!(
        report.complete(),
        "every file should have landed: {:?}",
        report.failures
    );
    assert_eq!(report.files.len(), files);

    let seen = arrivals.lock().expect("arrivals");
    assert_eq!(seen.len(), files, "one mint per file, none wasted");
    // The first arrival is the gate probe: one deliberate, serial mint that resolves before any
    // event fires so a refusal can still fall back to the save route. The window is everything
    // after it, and four of those went out together. Serialised intake cannot do this: its
    // arrivals are a round trip apart, so this gap alone would be >= 3 * mint.
    let window = &seen[1..];
    let burst = window[3] - window[0];
    assert!(
        burst < mint,
        "links resolved {burst:?} apart; no slot should wait a whole {mint:?} round trip for \
         the next link"
    );
    // And the whole intake stayed well inside the serialised cost of the same work.
    let total = seen[seen.len() - 1] - seen[0];
    assert!(
        total < mint * files as u32 * 2 / 3,
        "{files} links took {total:?}; serialised intake needs at least {:?}",
        mint * files as u32
    );
    cleanup(&paths);
}

/// A folder pull stopped mid-drain: the file that finished before the stop stays sealed on
/// disk, the row that was in flight retires as `Cancelled` — not `Failed` — and the run answers
/// the typed cancel with no `Done`, because its totals were never finalized. The reporter is
/// the trigger: it fires on the second row's first chunk, so the stop lands while that row is
/// provably open, and concurrency 1 keeps the ids positional. Which file comes second is the
/// mint window's to decide, so the disk assertions name counts, not names.
#[tokio::test]
async fn a_cancelled_folder_pull_seals_what_landed_and_retires_the_open_row() {
    use crate::progress::{Event, Reporter};
    let server = wiremock::MockServer::start().await;
    let arrivals = std::sync::Arc::new(std::sync::Mutex::new(Vec::<std::time::Instant>::new()));
    mount_slow_share(&server, 3, std::time::Duration::ZERO, arrivals).await;

    let paths = sandbox("cancel-drain");
    let ops = mocked_ops(&server, &paths).await;
    let out = paths.state_dir.join("out");
    let fetch = Fetch {
        to: Some(out.clone()),
        recursive: true,
        concurrency: 1,
        ..Default::default()
    };
    let cancel = tokio_util::sync::CancellationToken::new();
    let stop = cancel.clone();
    let events = std::sync::Arc::new(std::sync::Mutex::new(Vec::<Event>::new()));
    let seen = std::sync::Arc::clone(&events);
    let reporter: Reporter = std::sync::Arc::new(move |event| {
        if matches!(event, Event::Chunk { id: 2, .. }) {
            stop.cancel();
        }
        seen.lock().expect("events").push(event);
    });

    let error = ops
        .get_share_with_password(
            None,
            "https://1024terabox.com/s/1AbCdEf",
            None,
            &fetch,
            &reporter,
            &cancel,
        )
        .await
        .expect_err("the run was stopped mid-drain");
    assert!(matches!(error, TeraBoxError::Cancelled), "got {error:?}");

    // Exactly the file that finished before the stop is sealed, whole; the stopped file is a
    // resumable partial, and the file never reached leaves nothing behind.
    let sealed: Vec<_> = std::fs::read_dir(&out)
        .expect("out dir")
        .flatten()
        .filter(|e| e.path().is_file())
        .collect();
    assert_eq!(
        sealed.len(),
        1,
        "one file finished before the stop: {sealed:?}"
    );
    assert_eq!(
        std::fs::read(sealed[0].path()).expect("sealed bytes"),
        b"abc"
    );
    let jobs = crate::transfer::incomplete(&paths.state_dir);
    assert_eq!(jobs.len(), 1, "one resumable partial: {jobs:?}");
    assert_ne!(
        jobs[0].target.as_deref(),
        Some(sealed[0].path().as_path()),
        "the partial is the stopped file, not the sealed one"
    );

    let events = events.lock().expect("events");
    assert!(
        events
            .iter()
            .any(|e| matches!(e, Event::Fetched { id: 1, .. })),
        "the finished file retired normally: {events:?}"
    );
    let cancelled: Vec<_> = events
        .iter()
        .filter(|e| matches!(e, Event::Cancelled { .. }))
        .collect();
    assert_eq!(
        cancelled.len(),
        1,
        "exactly the open row retires: {events:?}"
    );
    assert!(
        matches!(cancelled[0], Event::Cancelled { id: Some(2) }),
        "the row `Started` opened is the one retired: {events:?}"
    );
    assert!(
        !events.iter().any(|e| matches!(e, Event::Failed { .. })),
        "a cancelled run reports no failures: {events:?}"
    );
    assert!(
        !events.iter().any(|e| matches!(e, Event::Done)),
        "the totals were never finalized: {events:?}"
    );
    cleanup(&paths);
}

/// A run stopped before it started owes the drive nothing: no `filemetas`, no listing, no
/// state on disk. The engine keeps this promise for a single pull; this is the ops-level one,
/// where the link resolution itself is a request the stop must not spend.
#[tokio::test]
async fn a_pre_cancelled_get_asks_the_drive_for_nothing() {
    let paths = sandbox("pre-cancelled-get");
    let server = wiremock::MockServer::start().await;
    let ops = mocked_ops(&server, &paths).await;
    let cancel = tokio_util::sync::CancellationToken::new();
    cancel.cancel();
    let error = ops
        .get_with_progress(
            None,
            "/big.bin",
            &Fetch::default(),
            &crate::progress::silent(),
            &cancel,
        )
        .await
        .expect_err("a cancelled run is not a fetch");
    assert!(matches!(error, TeraBoxError::Cancelled), "got {error:?}");
    assert!(
        server
            .received_requests()
            .await
            .expect("requests")
            .is_empty(),
        "a pre-cancelled get must not touch the wire"
    );
    cleanup(&paths);
}

// A stale sign is shared state: when the window is minting eight files at once and the pair
// ages out, eight callers wake to the same `errno 112`. Each asking `shorturlinfo` for itself
// would put a second request behind every link again — the cost this change exists to remove.
#[tokio::test]
async fn one_stale_sign_costs_the_window_one_refresh_not_one_per_file() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use wiremock::matchers::{method, path, path_regex};
    use wiremock::{Mock, MockServer, Request, ResponseTemplate};

    let files = 12usize;
    let server = MockServer::start().await;
    let asks = Arc::new(AtomicUsize::new(0));
    let asked = Arc::clone(&asks);
    let answered = Arc::new(AtomicUsize::new(0));
    // Every ask hands back a different pair, so a refresh is visible in the `sign` the client
    // sends next, and the count of asks is the count of refreshes.
    Mock::given(method("GET"))
        .and(path("/api/shorturlinfo"))
        .respond_with(move |_: &Request| {
            let n = asked.fetch_add(1, Ordering::SeqCst) + 1;
            ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "errno": 0, "title": "bulk", "fcount": files,
                "sign": format!("S{n}"), "timestamp": 1_700_000_000
            }))
        })
        .mount(&server)
        .await;
    let list: Vec<serde_json::Value> = (0..files)
        .map(|i| {
            serde_json::json!({
                "fs_id": 1000 + i as u64, "server_filename": format!("f{i:03}.bin"),
                "path": format!("/f{i:03}.bin"), "size": 3, "isdir": 0
            })
        })
        .collect();
    Mock::given(method("GET"))
        .and(path("/share/list"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "errno": 0, "share_id": "77", "uk": "88", "list": list
        })))
        .mount(&server)
        .await;
    // The pair the run started with is honoured for the gate probe and retired after it: that is
    // what an ageing sign looks like to a window of files asking at the same moment.
    let uri = server.uri();
    Mock::given(method("POST"))
        .and(path("/share/download"))
        .respond_with(move |r: &Request| {
            let sign = r
                .url
                .query_pairs()
                .find(|(k, _)| k == "sign")
                .map(|(_, v)| v.to_string())
                .unwrap_or_default();
            let n = answered.fetch_add(1, Ordering::SeqCst) + 1;
            let honoured = sign == "S2" || (sign == "S1" && n == 1);
            ResponseTemplate::new(200).set_body_json(if honoured {
                serde_json::json!({"errno": 0, "dlink": format!("{uri}/dl/f"), "size": 3})
            } else {
                serde_json::json!({"errno": 112})
            })
        })
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path_regex("^/dl/"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(b"abc".to_vec()))
        .mount(&server)
        .await;

    let paths = sandbox("sign-refresh");
    let ops = mocked_ops(&server, &paths).await;
    let fetch = Fetch {
        to: Some(paths.state_dir.join("out")),
        recursive: true,
        concurrency: 4,
        ..Default::default()
    };
    let report = ops
        .get_share(
            None,
            "https://1024terabox.com/s/1AbCdEf",
            &fetch,
            &crate::progress::silent(),
        )
        .await
        .expect("a retired sign is a refresh, not a failure");
    assert!(
        report.complete(),
        "every file landed: {:?}",
        report.failures
    );
    // One ask for the run's own metadata, one to replace the pair the window outlived — and,
    // unlike one per file, that total does not grow with the share.
    let refreshes = asks.load(Ordering::SeqCst);
    assert!(
        refreshes < files / 2,
        "{refreshes} shorturlinfo asks for {files} files: a shared refusal must be settled by \
         the first caller and replayed by the rest"
    );
    cleanup(&paths);
}

// The window is what keeps the slots fed, so it has to outrun them — while staying bounded so a
// link is never minted so early that it dies in the queue (~600 s of life).
#[test]
fn the_mint_window_outruns_the_slots_it_feeds_and_stays_bounded() {
    // `buffer_unordered(0)` panics, and a `--concurrency 0` from a script means "slowest".
    assert!(link_lookahead(0) > 0);
    for slots in 1..=16 {
        let window = link_lookahead(slots);
        assert!(
            window >= slots,
            "{slots} slots need at least {slots} links in flight, got {window}"
        );
    }
    for slots in [1usize, 4, 64, 4096] {
        assert!(
            (4..=32).contains(&link_lookahead(slots)),
            "the window stays bounded at {slots} slots"
        );
    }
}

#[tokio::test]
async fn a_command_acting_as_no_account_asks_before_anything_is_sent() {
    let paths = sandbox("put-noauth");
    let server = wiremock::MockServer::start().await;
    mount_drive(&server).await;
    let ops = Ops::new(paths.clone(), None).await.expect("ops");
    let root = local_tree("noauth", &[("a.txt", b"hello".as_slice())]);
    let error = ops
        .put(None, &[root.join("a.txt")], &Put::default())
        .await
        .unwrap_err();
    assert_eq!(error.kind(), "AuthRequired");
    let _ = std::fs::remove_dir_all(&root);
    cleanup(&paths);
}

// --- delete and share creation --------------------------------------------------

/// The fields of a urlencoded form body, decoded the way the server decodes them. A test
/// string-match on the raw body would be a test on percent-encoding, not on the request.
fn form_fields(body: &[u8]) -> std::collections::HashMap<String, String> {
    let text = String::from_utf8_lossy(body);
    url::Url::parse(&format!("http://x/?{text}"))
        .expect("form as query")
        .query_pairs()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

/// The one request of a run that hit `path`, for inspecting what actually went on the wire.
async fn the_request(server: &wiremock::MockServer, at: &str) -> Option<wiremock::Request> {
    server
        .received_requests()
        .await
        .expect("requests")
        .into_iter()
        .find(|r| r.url.path() == at)
}

// The delete is the one destructive drive write, so its dressing and body are pinned here:
// the desktop params (the gate refuses a web-dressed delete), the acting profile's devuid,
// the normalised-and-deduped `filelist`, and `async=2`.
#[tokio::test]
async fn a_delete_names_every_path_in_one_dressed_call() {
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/filemanager"))
        .and(query_param("opera", "delete"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"errno": 0, "taskid": 42})),
        )
        .expect(1)
        .mount(&server)
        .await;
    let paths = sandbox("delete-ok");
    let ops = mocked_ops(&server, &paths).await;

    // A slashless spelling and an exact repeat of the same path: one deletion, normalised.
    let report = ops
        .delete(None, &["a".to_string(), "/b".to_string(), "/a".to_string()])
        .await
        .expect("delete");
    assert!(report.complete());
    assert_eq!(report.deleted, ["/a".to_string(), "/b".to_string()]);

    let request = the_request(&server, "/api/filemanager")
        .await
        .expect("one call");
    assert!(
        request
            .url
            .query_pairs()
            .any(|(k, v)| k == "devuid" && v == "WORK-DEVICE"),
        "the delete must carry the acting profile's device id"
    );
    let fields = form_fields(&request.body);
    let filelist: Vec<String> =
        serde_json::from_str(fields.get("filelist").expect("filelist body")).expect("json");
    assert_eq!(filelist, ["/a".to_string(), "/b".to_string()]);
    assert_eq!(fields.get("async").map(String::as_str), Some("2"));
    cleanup(&paths);
}

// A refusal of the one path asked for is a typed error, not a report row: the whole command
// failed and its exit code has to say so.
#[tokio::test]
async fn a_refused_single_delete_is_an_error_and_a_refused_batch_is_a_report() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/filemanager"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"errno": 2})))
        .mount(&server)
        .await;
    let paths = sandbox("delete-refused");
    let ops = mocked_ops(&server, &paths).await;

    let error = ops.delete(None, &["/one".to_string()]).await.unwrap_err();
    assert_eq!(error.kind(), "Server");
    assert!(error.to_string().contains("/one"), "{error}");

    // Several paths: rows, so one refusal does not hide the others — and the root guard
    // still fires before any request.
    let report = ops
        .delete(None, &["/one".to_string(), "/two".to_string()])
        .await
        .expect("report, not error");
    assert!(!report.complete());
    assert_eq!(report.failures.len(), 2);
    assert_eq!(
        ops.delete(None, &["/".to_string()])
            .await
            .unwrap_err()
            .kind(),
        "DriveRoot"
    );
    cleanup(&paths);
}

// A second `DELETE_BATCH` chunk fired while the first `async=2` delete is still running
// server-side answers `errno 111`; `Ops::delete` waits it out and retries the batch instead of
// failing every file past the first 100.
#[tokio::test]
async fn a_delete_batch_retries_while_an_async_task_is_running() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, Request, ResponseTemplate};

    let server = MockServer::start().await;
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_ref = calls.clone();
    Mock::given(method("POST"))
        .and(path("/api/filemanager"))
        .respond_with(move |_req: &Request| {
            let n = calls_ref.fetch_add(1, Ordering::SeqCst);
            if n == 1 {
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"errno": 111}))
            } else {
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"errno": 0, "taskid": n}))
            }
        })
        .mount(&server)
        .await;
    let paths = sandbox("delete-retry-111");
    let ops = mocked_ops(&server, &paths).await;

    let targets: Vec<String> = (0..101).map(|i| format!("/f{i}")).collect();
    let report = ops.delete(None, &targets).await.expect("delete report");
    assert!(report.complete(), "failures: {:?}", report.failures);
    assert_eq!(report.deleted.len(), 101);
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    cleanup(&paths);
}

// Same busy queue, reported per item inside `info` (top-level `errno 12`) rather than as a
// top-level `111`. Only the busy rows are retried, and the batch completes once they drain.
#[tokio::test]
async fn a_delete_batch_retries_per_item_errno_111_rows() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, Request, ResponseTemplate};

    let server = MockServer::start().await;
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_ref = calls.clone();
    Mock::given(method("POST"))
        .and(path("/api/filemanager"))
        .respond_with(move |_req: &Request| {
            let n = calls_ref.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "errno": 12,
                    "info": [
                        {"path": "/a", "errno": 0},
                        {"path": "/b", "errno": 111},
                    ]
                }))
            } else {
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"errno": 0, "taskid": n}))
            }
        })
        .mount(&server)
        .await;
    let paths = sandbox("delete-retry-item-111");
    let ops = mocked_ops(&server, &paths).await;

    let report = ops
        .delete(None, &["/a".to_string(), "/b".to_string()])
        .await
        .expect("delete report");
    assert!(report.complete(), "failures: {:?}", report.failures);
    assert_eq!(report.deleted, vec!["/a".to_string(), "/b".to_string()]);
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    cleanup(&paths);
}

// `errno -6` is the service's `user not login`, and the client already knows that: `api/list` and
// the upload writes both map it to `AuthExpired`. The filemanager refusals did not, so an expired
// session reached every face as an *unmapped* server answer — no hint, no exit 4, and in the window
// no Sign in button. What one live delete printed was
// `unmapped server response (errno -6): /…: filemanager refused`.
#[tokio::test]
async fn an_expired_session_refuses_a_delete_as_an_auth_failure() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/filemanager"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "errno": -6,
            "errmsg": "user not login"
        })))
        .mount(&server)
        .await;
    let paths = sandbox("delete-expired");
    let ops = mocked_ops(&server, &paths).await;

    let error = ops.delete(None, &["/one".to_string()]).await.unwrap_err();
    assert_eq!(error.kind(), "AuthExpired", "{error}");
    assert_eq!(error.to_string(), "session expired");
    assert_eq!(error.hint(), Some("run `terabox auth login` again"));

    // A batch keeps its row-per-path shape — one refusal must not become an error that hides the
    // rest — but the row has to say the same thing in its reason.
    let report = ops
        .delete(None, &["/one".to_string(), "/two".to_string()])
        .await
        .expect("report, not error");
    assert!(report.deleted.is_empty());
    assert_eq!(report.failures.len(), 2);
    for failure in &report.failures {
        assert!(
            failure.reason.contains("session expired"),
            "{}: {}",
            failure.path,
            failure.reason
        );
    }
    cleanup(&paths);
}

// The same refusal on the two operas whose acceptance bar is `filemanager_accepted`.
#[tokio::test]
async fn an_expired_session_refuses_a_rename_and_a_move_as_an_auth_failure() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    mount_present(&server, "/old.md", 0).await;
    mount_absent(&server, "/new.md").await;
    mount_present(&server, "/archive", 1).await;
    mount_absent(&server, "/archive/old.md").await;
    Mock::given(method("POST"))
        .and(path("/api/filemanager"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "errno": -6,
            "errmsg": "user not login"
        })))
        .mount(&server)
        .await;
    let paths = sandbox("write-expired");
    let ops = mocked_ops(&server, &paths).await;

    let error = ops.rename(None, "/old.md", "new.md").await.unwrap_err();
    assert_eq!(error.kind(), "AuthExpired", "{error}");
    let error = ops
        .r#move(None, &["/old.md".to_string()], "/archive")
        .await
        .unwrap_err();
    assert_eq!(error.kind(), "AuthExpired", "{error}");
    cleanup(&paths);
}

// A code the client does *not* know stays `Server` — unmapped answers must not be guessed into a
// kind — but it now carries the server's own words, so drift is readable without a wire dump.
#[tokio::test]
async fn an_unmapped_filemanager_refusal_carries_the_servers_own_words() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/filemanager"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "errno": -420,
            "errmsg": "the drive said something new"
        })))
        .mount(&server)
        .await;
    let paths = sandbox("delete-unknown-code");
    let ops = mocked_ops(&server, &paths).await;

    let error = ops.delete(None, &["/one".to_string()]).await.unwrap_err();
    assert_eq!(error.kind(), "Server", "{error}");
    assert!(error.to_string().contains("-420"), "{error}");
    assert!(
        error.to_string().contains("the drive said something new"),
        "{error}"
    );
    assert!(error.to_string().contains("/one"), "{error}");
    cleanup(&paths);
}

// The other half of the same gap: an expired session answers `filemetas` at the top level with no
// `info` at all, and the probes read only `info[0]` — so a dead session looked like a missing path,
// and `rename` reported `NoSuchPath` for a folder sitting in the listing.
#[tokio::test]
async fn an_existence_probe_on_an_expired_session_is_not_a_missing_path() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/filemetas"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "errno": -6,
            "errmsg": "user not login"
        })))
        .expect(1..)
        .mount(&server)
        .await;
    let paths = sandbox("probe-expired");
    let ops = mocked_ops(&server, &paths).await;

    for outcome in [
        ops.rename(None, "/there.md", "renamed.md")
            .await
            .unwrap_err(),
        ops.r#move(None, &["/there.md".to_string()], "/somewhere")
            .await
            .unwrap_err(),
        ops.mkdir(None, "/there.md").await.unwrap_err(),
    ] {
        assert_eq!(outcome.kind(), "AuthExpired", "{outcome}");
    }
    cleanup(&paths);
}

// --- mkdir, rename, move ----------------------------------------------------------

/// A present entry for the exact single-target `filemetas` ask about `path` — the probe
/// shape the mkdir/rename/move guards ride. `isdir` says whether the entry is a folder.
async fn mount_present(server: &wiremock::MockServer, path: &str, isdir: u8) {
    use wiremock::matchers::{method, path as at, query_param};
    use wiremock::{Mock, ResponseTemplate};
    Mock::given(method("GET"))
        .and(at("/api/filemetas"))
        .and(query_param("target", serde_json::json!([path]).to_string()))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "errno": 0,
            "info": [{"path": path, "fs_id": 1, "isdir": isdir}]
        })))
        .mount(server)
        .await;
}

/// The live-confirmed missing answer for the exact single-target ask about `path`.
async fn mount_absent(server: &wiremock::MockServer, path: &str) {
    use wiremock::matchers::{method, path as at, query_param};
    use wiremock::{Mock, ResponseTemplate};
    Mock::given(method("GET"))
        .and(at("/api/filemetas"))
        .and(query_param("target", serde_json::json!([path]).to_string()))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "errno": 12, "info": [{"errno": -9}]
        })))
        .mount(server)
        .await;
}

// The twin regression: `api/create` on an existing path answers errno 0 and files a
// timestamped copy beside the original, so mkdir must probe first and refuse — a file at
// the asked path counts too, since the create call would land on it just the same.
#[tokio::test]
async fn a_mkdir_refuses_an_existing_path_without_calling_create() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    mount_present(&server, "/docs", 1).await;
    mount_present(&server, "/notes.md", 0).await;
    Mock::given(method("POST"))
        .and(path("/api/create"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&server)
        .await;
    let paths = sandbox("mkdir-exists");
    let ops = mocked_ops(&server, &paths).await;

    for existing in ["/docs", "/notes.md"] {
        let error = ops.mkdir(None, existing).await.unwrap_err();
        assert_eq!(error.kind(), "TargetExists");
        assert!(error.to_string().contains(existing), "{error}");
    }
    assert!(
        server
            .received_requests()
            .await
            .expect("requests")
            .iter()
            .all(|r| r.url.path() != "/api/create"),
        "an existing path must never reach api/create — that is how twins are filed"
    );
    cleanup(&paths);
}

// The probe precedes the create, the create carries the upload flow's live-confirmed form,
// and a slashless spelling is normalised in the op. The request order is pinned whole:
// probe (filemetas), staging listing (api/list), then the one create.
#[tokio::test]
async fn a_mkdir_probes_first_and_creates_only_a_missing_folder() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    mount_absent(&server, "/fresh").await;
    Mock::given(method("GET"))
        .and(path("/api/list"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"errno": 0, "list": []})),
        )
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/create"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"errno": 0})))
        .expect(1)
        .mount(&server)
        .await;
    let paths = sandbox("mkdir-ok");
    let ops = mocked_ops(&server, &paths).await;

    let report = ops.mkdir(None, "fresh").await.expect("mkdir");
    assert_eq!(report.created, "/fresh");
    assert_eq!(
        serde_json::to_value(&report).expect("json")["created"],
        serde_json::json!("/fresh"),
        "the report serializes for the --json face"
    );

    let seen = server.received_requests().await.expect("requests");
    // The membership ask is the vip dressing's own probe, not part of the mkdir sequence.
    let order: Vec<&str> = seen
        .iter()
        .map(|r| r.url.path())
        .filter(|p| *p != "/rest/2.0/membership/proxy/user")
        .collect();
    assert_eq!(
        order,
        ["/api/filemetas", "/api/list", "/api/create"],
        "the existence probe must precede any create call"
    );
    let request = the_request(&server, "/api/create")
        .await
        .expect("create call");
    assert!(
        request
            .url
            .query_pairs()
            .any(|(k, v)| k == "a" && v == "commit"),
        "the create rides ?a=commit"
    );
    assert!(
        request
            .url
            .query_pairs()
            .any(|(k, v)| k == "devuid" && v == "WORK-DEVICE"),
        "the create must carry the acting profile's device id"
    );
    let fields = form_fields(&request.body);
    assert_eq!(fields.get("path").map(String::as_str), Some("/fresh"));
    assert_eq!(fields.get("isdir").map(String::as_str), Some("1"));
    assert_eq!(fields.get("size").map(String::as_str), Some("0"));
    assert_eq!(fields.get("method").map(String::as_str), Some("post"));
    cleanup(&paths);
}

// Missing parents are built shallowest first, the upload flow's live-proven staging: whether
// api/create would build them itself is unconfirmed, so the op never relies on it.
#[tokio::test]
async fn a_mkdir_builds_missing_parents_shallowest_first() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    // Every path asked about is missing, and every listing is empty: the whole chain must
    // be created, one call per level.
    Mock::given(method("GET"))
        .and(path("/api/filemetas"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "errno": 12, "info": [{"errno": -9}]
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/list"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"errno": 0, "list": []})),
        )
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/create"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"errno": 0})))
        .expect(3)
        .mount(&server)
        .await;
    let paths = sandbox("mkdir-chain");
    let ops = mocked_ops(&server, &paths).await;

    let report = ops.mkdir(None, "a/b/c").await.expect("mkdir");
    assert_eq!(report.created, "/a/b/c");
    let created: Vec<String> = server
        .received_requests()
        .await
        .expect("requests")
        .iter()
        .filter(|r| r.url.path() == "/api/create")
        .map(|r| form_fields(&r.body).get("path").expect("path").clone())
        .collect();
    assert_eq!(
        created,
        ["/a".to_string(), "/a/b".to_string(), "/a/b/c".to_string()],
        "a child must never mkdir under an absent parent"
    );
    cleanup(&paths);
}

// The root always exists, so the probe refuses it without a single request — no account
// probe, no create, nothing on the wire.
#[tokio::test]
async fn a_mkdir_of_the_root_is_refused_without_a_single_request() {
    let server = wiremock::MockServer::start().await;
    let paths = sandbox("mkdir-root");
    let ops = mocked_ops(&server, &paths).await;
    for root in ["/", ""] {
        let error = ops.mkdir(None, root).await.unwrap_err();
        assert_eq!(error.kind(), "TargetExists");
    }
    assert!(
        server
            .received_requests()
            .await
            .expect("requests")
            .is_empty(),
        "the root refusal must cost no wire call"
    );
    cleanup(&paths);
}

// Live-confirmed via wire dump: creating `/apps` returns HTTP 200 with errno 102 and
// `{"errmsg":"param path is forbiden","errno":102}`. Surface the server's `errmsg` instead of
// hiding it behind a generic `api/create refused`.
#[tokio::test]
async fn a_mkdir_refused_with_errno_102_surfaces_the_server_reason() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};
    let server = MockServer::start().await;
    mount_absent(&server, "/apps").await;
    Mock::given(method("GET"))
        .and(path("/api/list"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"errno": 0, "list": []})),
        )
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/create"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "errno": 102,
            "errmsg": "param path is forbiden"
        })))
        .expect(1)
        .mount(&server)
        .await;
    let paths = sandbox("mkdir-errno-102");
    let ops = mocked_ops(&server, &paths).await;

    let error = ops.mkdir(None, "/apps").await.unwrap_err();
    match error {
        TeraBoxError::Server { errno, message } => {
            assert_eq!(errno, 102);
            assert!(
                message.contains("param path is forbiden"),
                "expected server errmsg in {message:?}"
            );
            assert!(
                message.contains("reserved/forbidden path"),
                "expected reserved/forbidden hint in {message:?}"
            );
        }
        other => panic!("expected Server errno 102, got {other:?}"),
    }
    cleanup(&paths);
}

// The rename wire shape (unconfirmed-live): opera=rename, an OBJECT filelist
// with exactly the path/newname keys, async=2, and the desktop dressing the delete rides.
#[tokio::test]
async fn a_rename_carries_the_object_filelist_and_desktop_dressing() {
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    mount_present(&server, "/old.md", 0).await;
    mount_absent(&server, "/new.md").await;
    Mock::given(method("POST"))
        .and(path("/api/filemanager"))
        .and(query_param("opera", "rename"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"errno": 0, "taskid": 7})),
        )
        .expect(1)
        .mount(&server)
        .await;
    let paths = sandbox("rename-ok");
    let ops = mocked_ops(&server, &paths).await;

    let report = ops.rename(None, "old.md", "new.md").await.expect("rename");
    assert_eq!(report.from, "/old.md");
    assert_eq!(report.to, "/new.md");
    assert_eq!(
        serde_json::to_value(&report).expect("json"),
        serde_json::json!({"from": "/old.md", "to": "/new.md"}),
        "the report serializes for the --json face"
    );

    let request = the_request(&server, "/api/filemanager")
        .await
        .expect("one call");
    assert!(
        request
            .url
            .query_pairs()
            .any(|(k, v)| k == "opera" && v == "rename"),
        "the opera rides the query"
    );
    assert!(
        request
            .url
            .query_pairs()
            .any(|(k, v)| k == "onnest" && v == "fail"),
        "the delete's nested policy rides along"
    );
    assert!(
        request
            .url
            .query_pairs()
            .any(|(k, v)| k == "devuid" && v == "WORK-DEVICE"),
        "the rename must carry the acting profile's device id"
    );
    assert!(
        request.url.query_pairs().any(|(k, _)| k == "logid"),
        "the desktop dressing, not the web params"
    );
    let fields = form_fields(&request.body);
    let filelist: serde_json::Value =
        serde_json::from_str(fields.get("filelist").expect("filelist body")).expect("json");
    assert_eq!(
        filelist,
        serde_json::json!([{"path": "/old.md", "newname": "new.md"}]),
        "an object array with exactly the path/newname keys"
    );
    assert_eq!(fields.get("async").map(String::as_str), Some("2"));
    cleanup(&paths);
}

// The name contract is client-side: every bad shape is refused before a session is even
// loaded, and the root is refused outright like a delete.
#[tokio::test]
async fn a_rename_refuses_a_bad_new_name_before_any_request() {
    let server = wiremock::MockServer::start().await;
    let paths = sandbox("rename-guard");
    let ops = mocked_ops(&server, &paths).await;
    for bad in ["", "a/b", ".", ".."] {
        let error = ops.rename(None, "/old.md", bad).await.unwrap_err();
        assert_eq!(error.kind(), "Internal", "newname {bad:?}");
    }
    assert_eq!(
        ops.rename(None, "/", "x").await.unwrap_err().kind(),
        "DriveRoot"
    );
    assert!(
        server
            .received_requests()
            .await
            .expect("requests")
            .is_empty(),
        "a client-side refusal must cost no wire call"
    );
    cleanup(&paths);
}

// The share_create convention: a source the drive does not hold is named before anything
// is written.
#[tokio::test]
async fn renaming_a_path_the_drive_does_not_hold_names_it() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    mount_absent(&server, "/gone.md").await;
    Mock::given(method("POST"))
        .and(path("/api/filemanager"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&server)
        .await;
    let paths = sandbox("rename-missing");
    let ops = mocked_ops(&server, &paths).await;

    let error = ops.rename(None, "gone.md", "new.md").await.unwrap_err();
    assert_eq!(error.kind(), "NoSuchPath");
    assert!(error.to_string().contains("/gone.md"), "{error}");
    cleanup(&paths);
}

// A name the folder already holds is refused by name before the write — the service's
// rename collision behaviour is unconfirmed, so it is never gambled on.
#[tokio::test]
async fn a_rename_onto_an_existing_name_is_refused_before_the_write() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    mount_present(&server, "/old.md", 0).await;
    mount_present(&server, "/new.md", 0).await;
    Mock::given(method("POST"))
        .and(path("/api/filemanager"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&server)
        .await;
    let paths = sandbox("rename-collision");
    let ops = mocked_ops(&server, &paths).await;

    let error = ops.rename(None, "/old.md", "new.md").await.unwrap_err();
    assert_eq!(error.kind(), "TargetExists");
    assert!(error.to_string().contains("/new.md"), "{error}");
    cleanup(&paths);
}

// The move wire shape (unconfirmed-live): opera=move, an OBJECT filelist with
// exactly the path/dest/newname keys (newname = the source basename), async=2, desktop
// dressing. Both the source and the destination are normalised in the op.
#[tokio::test]
async fn a_move_carries_dest_and_basename_in_the_object_filelist() {
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    mount_present(&server, "/docs/a.md", 0).await;
    mount_present(&server, "/archive", 1).await;
    mount_absent(&server, "/archive/a.md").await;
    Mock::given(method("POST"))
        .and(path("/api/filemanager"))
        .and(query_param("opera", "move"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"errno": 0, "taskid": 9})),
        )
        .expect(1)
        .mount(&server)
        .await;
    let paths = sandbox("move-ok");
    let ops = mocked_ops(&server, &paths).await;

    let report = ops
        .r#move(None, &["docs/a.md".to_string()], "archive")
        .await
        .expect("move");
    assert_eq!(report.moved.len(), 1);
    assert_eq!(report.moved[0].from, "/docs/a.md");
    assert_eq!(report.moved[0].to, "/archive/a.md");
    assert_eq!(
        serde_json::to_value(&report).expect("json"),
        serde_json::json!({"moved": [{"from": "/docs/a.md", "to": "/archive/a.md"}]}),
        "the report serializes for the --json face"
    );

    let request = the_request(&server, "/api/filemanager")
        .await
        .expect("one call");
    assert!(
        request
            .url
            .query_pairs()
            .any(|(k, v)| k == "opera" && v == "move"),
        "the opera rides the query"
    );
    assert!(
        request
            .url
            .query_pairs()
            .any(|(k, v)| k == "onnest" && v == "fail"),
        "the delete's nested policy rides along"
    );
    assert!(
        request
            .url
            .query_pairs()
            .any(|(k, v)| k == "devuid" && v == "WORK-DEVICE"),
        "the move must carry the acting profile's device id"
    );
    assert!(
        request.url.query_pairs().any(|(k, _)| k == "logid"),
        "the desktop dressing, not the web params"
    );
    let fields = form_fields(&request.body);
    let filelist: serde_json::Value =
        serde_json::from_str(fields.get("filelist").expect("filelist body")).expect("json");
    assert_eq!(
        filelist,
        serde_json::json!([{"path": "/docs/a.md", "dest": "/archive", "newname": "a.md"}]),
        "an object array with exactly the path/dest/newname keys"
    );
    assert_eq!(fields.get("async").map(String::as_str), Some("2"));
    cleanup(&paths);
}

#[tokio::test]
async fn moving_a_path_the_drive_does_not_hold_names_it() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    mount_absent(&server, "/gone.md").await;
    Mock::given(method("POST"))
        .and(path("/api/filemanager"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&server)
        .await;
    let paths = sandbox("move-missing-src");
    let ops = mocked_ops(&server, &paths).await;

    let error = ops
        .r#move(None, &["gone.md".to_string()], "/archive")
        .await
        .unwrap_err();
    assert_eq!(error.kind(), "NoSuchPath");
    assert!(error.to_string().contains("/gone.md"), "{error}");
    cleanup(&paths);
}

// coreutils semantics: for a single source, a non-existent destination whose parent is missing
// is NoSuchPath and an existing file at destination is TargetExists; for multiple sources,
// the destination must exist as a folder.
#[tokio::test]
async fn a_move_into_a_missing_folder_is_refused() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    mount_present(&server, "/a.md", 0).await;
    mount_present(&server, "/b.md", 0).await;
    mount_absent(&server, "/nope").await;
    mount_absent(&server, "/nope/sub").await;
    mount_present(&server, "/file.bin", 0).await;
    Mock::given(method("POST"))
        .and(path("/api/filemanager"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&server)
        .await;
    let paths = sandbox("move-missing-dest");
    let ops = mocked_ops(&server, &paths).await;

    let error = ops
        .r#move(None, &["/a.md".to_string()], "/nope/sub")
        .await
        .unwrap_err();
    assert_eq!(error.kind(), "NoSuchPath");
    assert!(error.to_string().contains("/nope"), "{error}");

    let error = ops
        .r#move(None, &["/a.md".to_string()], "/file.bin")
        .await
        .unwrap_err();
    assert_eq!(error.kind(), "TargetExists");
    assert!(error.to_string().contains("/file.bin"), "{error}");

    let error = ops
        .r#move(None, &["/a.md".to_string(), "/b.md".to_string()], "/nope")
        .await
        .unwrap_err();
    assert_eq!(error.kind(), "NoSuchPath");
    assert!(error.to_string().contains("/nope"), "{error}");

    let error = ops
        .r#move(
            None,
            &["/a.md".to_string(), "/b.md".to_string()],
            "/file.bin",
        )
        .await
        .unwrap_err();
    assert_eq!(error.kind(), "Internal");
    cleanup(&paths);
}

#[tokio::test]
async fn a_move_supports_batch_into_folder_and_single_source_rename() {
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    mount_present(&server, "/docs/a.md", 0).await;
    mount_present(&server, "/docs/b.md", 0).await;
    mount_present(&server, "/archive", 1).await;
    mount_absent(&server, "/archive/a.md").await;
    mount_absent(&server, "/archive/b.md").await;
    mount_absent(&server, "/archive/renamed.md").await;
    Mock::given(method("POST"))
        .and(path("/api/filemanager"))
        .and(query_param("opera", "move"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"errno": 0, "taskid": 21})),
        )
        .expect(2)
        .mount(&server)
        .await;
    let paths = sandbox("move-batch-and-rename");
    let ops = mocked_ops(&server, &paths).await;

    let batch = ops
        .r#move(
            None,
            &["/docs/a.md".to_string(), "/docs/b.md".to_string()],
            "/archive",
        )
        .await
        .expect("batch move");
    assert_eq!(batch.moved.len(), 2);
    assert_eq!(batch.moved[0].to, "/archive/a.md");
    assert_eq!(batch.moved[1].to, "/archive/b.md");

    let renamed = ops
        .r#move(None, &["/docs/a.md".to_string()], "/archive/renamed.md")
        .await
        .expect("move+rename");
    assert_eq!(renamed.moved.len(), 1);
    assert_eq!(renamed.moved[0].from, "/docs/a.md");
    assert_eq!(renamed.moved[0].to, "/archive/renamed.md");
    cleanup(&paths);
}

// No --force promise: the service ignores ondup=overwrite (live-confirmed for upload), so
// a name the destination already holds is refused before anything moves.
#[tokio::test]
async fn a_move_onto_an_existing_name_is_refused_before_anything_moves() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    mount_present(&server, "/docs/a.md", 0).await;
    mount_present(&server, "/archive", 1).await;
    mount_present(&server, "/archive/a.md", 0).await;
    Mock::given(method("POST"))
        .and(path("/api/filemanager"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&server)
        .await;
    let paths = sandbox("move-collision");
    let ops = mocked_ops(&server, &paths).await;

    let error = ops
        .r#move(None, &["/docs/a.md".to_string()], "/archive")
        .await
        .unwrap_err();
    assert_eq!(error.kind(), "TargetExists");
    assert!(error.to_string().contains("/archive/a.md"), "{error}");
    cleanup(&paths);
}

#[tokio::test]
async fn moving_the_root_is_refused_without_a_single_request() {
    let server = wiremock::MockServer::start().await;
    let paths = sandbox("move-root");
    let ops = mocked_ops(&server, &paths).await;
    assert_eq!(
        ops.r#move(None, &["/".to_string()], "/archive")
            .await
            .unwrap_err()
            .kind(),
        "DriveRoot"
    );
    assert!(
        server
            .received_requests()
            .await
            .expect("requests")
            .is_empty(),
        "the root refusal must cost no wire call"
    );
    cleanup(&paths);
}

// Acceptance is the bar: a refused single-path write is a typed Server error naming the
// path, the single-path delete convention — not a report that looks like success.
#[tokio::test]
async fn a_refused_rename_or_move_is_a_typed_error() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    mount_present(&server, "/old.md", 0).await;
    mount_absent(&server, "/new.md").await;
    mount_present(&server, "/docs/a.md", 0).await;
    mount_present(&server, "/archive", 1).await;
    mount_absent(&server, "/archive/a.md").await;
    Mock::given(method("POST"))
        .and(path("/api/filemanager"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"errno": 2})))
        .mount(&server)
        .await;
    let paths = sandbox("fm-refused");
    let ops = mocked_ops(&server, &paths).await;

    let error = ops.rename(None, "/old.md", "new.md").await.unwrap_err();
    assert_eq!(error.kind(), "Server");
    assert!(error.to_string().contains("/old.md"), "{error}");
    let error = ops
        .r#move(None, &["/docs/a.md".to_string()], "/archive")
        .await
        .unwrap_err();
    assert_eq!(error.kind(), "Server");
    assert!(error.to_string().contains("/docs/a.md"), "{error}");
    cleanup(&paths);
}

/// The `filemetas` answer both share-creation tests share: two paths, one a folder.
async fn mount_fs_ids(server: &wiremock::MockServer) {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, ResponseTemplate};
    Mock::given(method("GET"))
        .and(path("/api/filemetas"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "errno": 0,
            "info": [
                {"path": "/notes.md", "fs_id": 11},
                {"path": "/photos", "fs_id": 12, "isdir": 1}
            ]
        })))
        .mount(server)
        .await;
}

// Share creation rides the *web* params on a plain session — the verify gate is on taking,
// not giving — and its body is the shape the service's own dialog builds: exclusive
// `public=1`/`pwd`, `path_list` and `fid_list` paired by position.
#[tokio::test]
async fn a_created_share_carries_the_paths_and_ids_the_service_wants() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    mount_fs_ids(&server).await;
    Mock::given(method("POST"))
        .and(path("/share/pset"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "errno": 0,
            "link": "https://1024terabox.com/s/1AbC",
            "shorturl": "1AbC",
            "shareid": 857910821240u64,
            "expiretime": 0
        })))
        .expect(1)
        .mount(&server)
        .await;
    let paths = sandbox("share-create");
    let ops = mocked_ops(&server, &paths).await;

    let created = ops
        .share_create(
            None,
            &["notes.md".to_string(), "/photos".to_string()],
            &ShareCreate::default(),
        )
        .await
        .expect("created");
    assert_eq!(created.link, "https://1024terabox.com/s/1AbC");
    assert_eq!(created.shorturl.as_deref(), Some("1AbC"));
    assert_eq!(created.shareid, Some(857910821240));
    assert_eq!(created.expires_at, None, "expiretime 0 is a forever link");
    assert_eq!(created.password, None);

    let request = the_request(&server, "/share/pset")
        .await
        .expect("pset call");
    assert!(
        request
            .url
            .query_pairs()
            .any(|(k, v)| k == "app_id" && v == "250528"),
        "creation rides the web params"
    );
    assert!(
        !request.url.query_pairs().any(|(k, _)| k == "devuid"),
        "…and not the desktop dressing"
    );
    let fields = form_fields(&request.body);
    assert_eq!(fields.get("schannel").map(String::as_str), Some("0"));
    assert_eq!(fields.get("public").map(String::as_str), Some("1"));
    assert_eq!(fields.get("period").map(String::as_str), Some("0"));
    assert_eq!(
        fields.get("channel_list").map(String::as_str),
        Some("[0]"),
        "the dialog's own channel_list, verbatim"
    );
    let path_list: Vec<String> =
        serde_json::from_str(fields.get("path_list").expect("path_list")).expect("json");
    assert_eq!(
        path_list,
        ["/notes.md".to_string(), "/photos".to_string()],
        "a slashless spelling is normalised before it is shared"
    );
    let fid_list: Vec<u64> =
        serde_json::from_str(fields.get("fid_list").expect("fid_list")).expect("json");
    assert_eq!(fid_list, [11, 12], "ids paired with the paths by position");
    assert!(!fields.contains_key("pwd"), "a public link carries no code");
    cleanup(&paths);
}

// The protected shape: `schannel=4` trades `public=1` for the code, and the period rides
// through verbatim.
#[tokio::test]
async fn a_protected_share_trades_public_for_the_code() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    mount_fs_ids(&server).await;
    Mock::given(method("POST"))
        .and(path("/share/pset"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "errno": 0,
            "link": "https://1024terabox.com/s/1XyZ",
            "expiretime": 1893456000
        })))
        .mount(&server)
        .await;
    let paths = sandbox("share-pwd");
    let ops = mocked_ops(&server, &paths).await;

    let created = ops
        .share_create(
            None,
            &["/notes.md".to_string()],
            &ShareCreate {
                period: 7,
                password: Some("ab12".to_string()),
            },
        )
        .await
        .expect("created");
    assert_eq!(created.password.as_deref(), Some("ab12"));
    assert_eq!(created.expires_at, Some(1893456000));

    let request = the_request(&server, "/share/pset")
        .await
        .expect("pset call");
    let fields = form_fields(&request.body);
    assert_eq!(fields.get("schannel").map(String::as_str), Some("4"));
    assert_eq!(fields.get("pwd").map(String::as_str), Some("ab12"));
    assert_eq!(fields.get("period").map(String::as_str), Some("7"));
    assert!(
        !fields.contains_key("public"),
        "the two shapes are exclusive"
    );

    // A wrong-shaped code is refused before a session is even loaded.
    assert_eq!(
        ops.share_create(
            None,
            &["/notes.md".to_string()],
            &ShareCreate {
                period: 7,
                password: Some("toolong".to_string()),
            },
        )
        .await
        .unwrap_err()
        .kind(),
        "Internal"
    );
    cleanup(&paths);
}

// The fs_id resolution doubles as the existence check: a path the drive does not hold is
// named in the refusal, and no link is created — a typo must not produce a share that
// quietly lacks a file.
#[tokio::test]
async fn sharing_a_path_the_drive_does_not_hold_names_it_and_creates_nothing() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/filemetas"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "errno": 12, "info": [{"errno": -9}]
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/share/pset"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&server)
        .await;
    let paths = sandbox("share-missing");
    let ops = mocked_ops(&server, &paths).await;

    let error = ops
        .share_create(
            None,
            &["gone.md".to_string(), "/photos".to_string()],
            &ShareCreate::default(),
        )
        .await
        .unwrap_err();
    assert_eq!(error.kind(), "NoSuchPath");
    let message = error.to_string();
    assert!(message.contains("/gone.md"), "{message}");
    assert!(message.contains("/photos"), "{message}");
    cleanup(&paths);
}

// The bug this pins, from a live 12-way run: 17 refused mints retried inside the same second, so
// they all hit the same server-side rate limit again. A fixed sleep cannot spread a window; a
// per-path schedule can.
#[test]
fn a_window_of_refused_mints_does_not_come_back_together() {
    let delays: Vec<u64> = (0..17)
        .map(|i| format!("/Sets/Chaewon/261107 Chaewon 923/038A{i:04}.JPG"))
        .map(|p| mint_retry_delay(&p, 1).as_millis() as u64)
        .collect();
    let distinct: std::collections::HashSet<u64> = delays.iter().copied().collect();
    assert!(
        distinct.len() > delays.len() / 2,
        "a window of 17 retries landed on only {} distinct delays: {delays:?}",
        distinct.len()
    );
    let span = delays.iter().max().unwrap() - delays.iter().min().unwrap();
    assert!(span > 1_000, "the window spread only {span} ms: {delays:?}");
}

#[test]
fn a_mint_retry_always_waits_a_little() {
    for attempt in 1..=3 {
        assert!(
            mint_retry_delay("/a/b.JPG", attempt) > std::time::Duration::ZERO,
            "attempt {attempt} retried immediately, which only re-issues the refused request"
        );
    }
}

#[test]
fn a_later_attempt_waits_longer_and_stays_bounded() {
    // The spread is per path, so compare one path, where only the growth term moves.
    let p = "/Sets/a/038A0701.JPG";
    let delay = |a| mint_retry_delay(p, a).as_millis() as u64;
    assert!(
        delay(1) < delay(2) && delay(2) < delay(3),
        "{p} did not back off"
    );
    let cap = MINT_SPREAD.as_millis() + MINT_BACKOFF_MAX.as_millis();
    for attempt in 1..12 {
        assert!(
            delay(attempt) as u128 <= cap,
            "attempt {attempt} waited {} ms, over the {cap} ms ceiling",
            delay(attempt)
        );
    }
}

#[test]
fn the_mint_schedule_is_reproducible() {
    // Deterministic on purpose: a `--wire-dump` replay and a failing test both need to expect the
    // same schedule, which a random draw would forfeit for no benefit.
    for attempt in 1..=MINT_RETRIES {
        assert_eq!(
            mint_retry_delay("/Sets/a/038A0701.JPG", attempt),
            mint_retry_delay("/Sets/a/038A0701.JPG", attempt)
        );
    }
}

// --- drive search -------------------------------------------------------------------

/// What a test asked the walk for, spelled positionally because a test's whole point is the
/// one figure it moves.
fn ask(key: &str, dir: &str, recursive: bool, folders_only: bool, limit: u32) -> SearchQuery {
    SearchQuery {
        key: key.to_string(),
        dir: dir.to_string(),
        recursive,
        folders_only,
        limit,
    }
}

/// One page of a search answer: `count` api/list-shaped entries named f{start}…, and the
/// `has_more` flag the walk is driven by.
fn search_page(start: usize, count: usize, has_more: u8) -> serde_json::Value {
    let list: Vec<serde_json::Value> = (start..start + count)
        .map(|i| {
            serde_json::json!({
                "server_filename": format!("f{i}.bin"),
                "path": format!("/docs/f{i}.bin"),
                "isdir": 0,
                "size": i,
                "server_mtime": 1_700_000_000 + i,
                "fs_id": 1000 + i
            })
        })
        .collect();
    serde_json::json!({"errno": 0, "has_more": has_more, "list": list})
}

/// One page of a search answer mixing `dirs` folders (named d{i}) and `files` files
/// (named f{i}.bin), api/list-shaped like [`search_page`] — the folders-only filter's
/// raw material.
fn search_mixed_page(dirs: usize, files: usize, has_more: u8) -> serde_json::Value {
    let mut list: Vec<serde_json::Value> = (0..dirs)
        .map(|i| {
            serde_json::json!({
                "server_filename": format!("d{i}"),
                "path": format!("/docs/d{i}"),
                "isdir": 1,
                "size": 0,
                "server_mtime": 1_700_000_000 + i,
                "fs_id": 2000 + i
            })
        })
        .collect();
    list.extend((0..files).map(|i| {
        serde_json::json!({
            "server_filename": format!("f{i}.bin"),
            "path": format!("/docs/f{i}.bin"),
            "isdir": 0,
            "size": i,
            "server_mtime": 1_700_000_000 + i,
            "fs_id": 1000 + i
        })
    }));
    serde_json::json!({"errno": 0, "has_more": has_more, "list": list})
}

/// The page number a search request carried.
fn search_page_number(request: &wiremock::Request) -> u32 {
    request
        .url
        .query_pairs()
        .find(|(k, _)| k == "page")
        .and_then(|(_, v)| v.parse().ok())
        .expect("page in the query")
}

/// Every request a run sent to `api/search`, in order.
async fn search_requests(server: &wiremock::MockServer) -> Vec<wiremock::Request> {
    server
        .received_requests()
        .await
        .expect("requests")
        .into_iter()
        .filter(|r| r.url.path() == "/api/search")
        .collect()
}

// The walk is driven by has_more, not by page fullness: page 1 says more, page 2 says
// stop, and the report holds both pages whole. The dressing is pinned on the wire — the
// web params (api/list works without jsToken here; search tries the same), the dir
// normalised in the op, and the fixed time-desc order.
#[tokio::test]
async fn a_search_walks_pages_until_has_more_says_stop() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[derive(Clone)]
    struct TwoPages;
    impl wiremock::Respond for TwoPages {
        fn respond(&self, request: &wiremock::Request) -> wiremock::ResponseTemplate {
            let body = match search_page_number(request) {
                1 => search_page(0, 2, 1),
                2 => search_page(2, 1, 0),
                _ => search_page(0, 0, 0),
            };
            ResponseTemplate::new(200).set_body_json(body)
        }
    }

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/search"))
        .respond_with(TwoPages)
        .mount(&server)
        .await;
    let paths = sandbox("search-pages");
    let ops = mocked_ops(&server, &paths).await;

    let report = ops
        .search(None, &ask("f", "docs", true, false, 100))
        .await
        .expect("search");
    assert_eq!(report.entries.len(), 3, "both pages, whole");
    assert_eq!(report.entries[2].name, "f2.bin");
    assert_eq!(report.seen, 3, "every entry the two pages returned");
    assert!(!report.truncated);
    assert_eq!(report.reason, None);
    assert_eq!(
        serde_json::to_value(&report).expect("json")["truncated"],
        serde_json::json!(false),
        "the report serializes for the --json face"
    );
    assert_eq!(
        serde_json::to_value(&report).expect("json")["seen"],
        serde_json::json!(3),
        "seen rides the --json face too"
    );

    let seen = search_requests(&server).await;
    let pages: Vec<u32> = seen.iter().map(search_page_number).collect();
    assert_eq!(pages, [1, 2], "1-based pages, walked in order");
    let first = &seen[0];
    for (key, value) in [
        ("key", "f"),
        ("dir", "/docs"),
        ("recursion", "1"),
        ("num", "100"),
        ("order", "time"),
        ("desc", "1"),
        ("app_id", "250528"),
        ("channel", "dubox"),
        ("web", "1"),
        ("clienttype", "0"),
    ] {
        assert!(
            first.url.query_pairs().any(|(k, v)| k == key && v == value),
            "{key}={value} missing on {}",
            first.url
        );
    }

    // A limit that fills exactly on a page boundary with has_more still 1 is a
    // truncation too: matches remain unasked even though no page was cut.
    let capped = ops
        .search(None, &ask("f", "/docs", true, false, 2))
        .await
        .expect("capped");
    assert_eq!(capped.entries.len(), 2);
    assert_eq!(capped.seen, 2);
    assert!(capped.truncated);
    assert_eq!(capped.reason, Some("limit"));
    cleanup(&paths);
}

// Search answers are api/list-shaped, so the listing parser is reused whole: name,
// path, folder flag, size and mtime all come off the same fields.
#[tokio::test]
async fn search_entries_reuse_the_listing_parser() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/search"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "errno": 0,
            "has_more": 0,
            "list": [
                {"server_filename": "photos", "path": "/photos", "isdir": 1,
                 "size": 0, "server_mtime": 1_600_000_000, "fs_id": 7},
                {"server_filename": "a.md", "path": "/docs/a.md", "isdir": 0,
                 "size": 42, "server_mtime": 1_700_000_123, "fs_id": 8}
            ]
        })))
        .expect(1)
        .mount(&server)
        .await;
    let paths = sandbox("search-entry");
    let ops = mocked_ops(&server, &paths).await;

    let report = ops
        .search(None, &ask("a", "/", true, false, 100))
        .await
        .expect("search");
    assert_eq!(report.entries.len(), 2);
    assert_eq!(report.seen, 2);
    let folder = &report.entries[0];
    assert_eq!(folder.name, "photos");
    assert_eq!(folder.path, "/photos");
    assert!(folder.is_dir);
    let file = &report.entries[1];
    assert_eq!(file.name, "a.md");
    assert_eq!(file.path, "/docs/a.md");
    assert!(!file.is_dir);
    assert_eq!(file.size, 42);
    assert_eq!(file.mtime, Some(1_700_000_123));
    assert!(!report.truncated);
    cleanup(&paths);
}

// The limit slices the page it lands on, and the cut is reported even when the server
// said that page was the last: truncation is about what was kept, not just has_more.
// A limit that exactly matches a complete answer is not a truncation.
#[tokio::test]
async fn a_search_limit_cuts_the_page_and_reports_truncation() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/search"))
        .respond_with(ResponseTemplate::new(200).set_body_json(search_page(0, 5, 0)))
        .mount(&server)
        .await;
    let paths = sandbox("search-limit");
    let ops = mocked_ops(&server, &paths).await;

    let report = ops
        .search(None, &ask("f", "/docs", true, false, 3))
        .await
        .expect("cut");
    assert_eq!(report.entries.len(), 3);
    assert_eq!(report.entries[2].name, "f2.bin");
    assert_eq!(
        report.seen, 5,
        "the whole page was asked past, not just the kept 3"
    );
    assert!(report.truncated);
    assert_eq!(report.reason, Some("limit"));
    assert_eq!(
        search_requests(&server).await.len(),
        1,
        "the cut ends the walk before another page is asked"
    );

    let whole = ops
        .search(None, &ask("f", "/docs", true, false, 5))
        .await
        .expect("exact");
    assert_eq!(whole.entries.len(), 5);
    assert_eq!(whole.seen, 5);
    assert!(
        !whole.truncated,
        "a limit that matches the whole answer cuts nothing"
    );
    assert_eq!(whole.reason, None);
    cleanup(&paths);
}

// The request budget: a key that matches the whole drive stops at SEARCH_MAX_PAGES
// pages with has_more still 1, and the report names the cap rather than rendering the
// first 3000 matches as everything. (The constant grew 10 → 30 for file-heavy drives;
// the expectations follow it.)
#[tokio::test]
async fn a_search_stops_at_the_page_cap_with_more_unasked() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[derive(Clone)]
    struct Endless;
    impl wiremock::Respond for Endless {
        fn respond(&self, request: &wiremock::Request) -> wiremock::ResponseTemplate {
            let page = search_page_number(request) as usize;
            let size = super::SEARCH_PAGE_SIZE as usize;
            ResponseTemplate::new(200).set_body_json(search_page((page - 1) * size, size, 1))
        }
    }

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/search"))
        .respond_with(Endless)
        .mount(&server)
        .await;
    let paths = sandbox("search-cap");
    let ops = mocked_ops(&server, &paths).await;

    let report = ops
        .search(None, &ask("f", "/", true, false, 5000))
        .await
        .expect("capped walk");
    assert_eq!(report.entries.len(), 3000);
    assert_eq!(report.entries[2999].name, "f2999.bin");
    assert_eq!(report.seen, 3000, "thirty full pages, no repeats");
    assert!(report.truncated);
    assert_eq!(report.reason, Some("page-cap"));
    let seen = search_requests(&server).await;
    assert_eq!(
        seen.len(),
        super::SEARCH_MAX_PAGES as usize,
        "exactly the page cap, no more"
    );
    let pages: Vec<u32> = seen.iter().map(search_page_number).collect();
    assert_eq!(pages, (1..=super::SEARCH_MAX_PAGES).collect::<Vec<_>>());
    cleanup(&paths);
}

// Nothing matched is an empty report, not a truncation — and the non-recursive ask
// rides recursion=0 with the root normalised from an empty scope.
#[tokio::test]
async fn an_empty_search_is_an_empty_report_not_a_truncation() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/search"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"errno": 0, "has_more": 0, "list": []})),
        )
        .expect(1)
        .mount(&server)
        .await;
    let paths = sandbox("search-empty");
    let ops = mocked_ops(&server, &paths).await;

    let report = ops
        .search(None, &ask("nothing", "", false, false, 100))
        .await
        .expect("empty");
    assert!(report.entries.is_empty());
    assert_eq!(report.seen, 0, "the server named nothing");
    assert!(!report.truncated);
    assert_eq!(report.reason, None);
    let request = the_request(&server, "/api/search").await.expect("one call");
    assert!(
        request
            .url
            .query_pairs()
            .any(|(k, v)| k == "dir" && v == "/"),
        "an empty scope normalises to the root in the op"
    );
    assert!(
        request
            .url
            .query_pairs()
            .any(|(k, v)| k == "recursion" && v == "0"),
        "a non-recursive search asks recursion=0"
    );
    cleanup(&paths);
}

// The key contract is client-side: an empty or whitespace-only term is refused before
// a session is even loaded, let alone a request sent.
#[tokio::test]
async fn an_empty_search_key_is_refused_before_any_request() {
    let server = wiremock::MockServer::start().await;
    let paths = sandbox("search-guard");
    let ops = mocked_ops(&server, &paths).await;
    for bad in ["", "   ", "\t\n"] {
        let error = ops
            .search(None, &ask(bad, "/", true, false, 100))
            .await
            .unwrap_err();
        assert_eq!(error.kind(), "Internal", "key {bad:?}");
    }
    assert!(
        server
            .received_requests()
            .await
            .expect("requests")
            .is_empty(),
        "a client-side refusal must cost no wire call"
    );
    cleanup(&paths);
}

// A zero cap asks nothing — and says so: the report never claims a completeness it did
// not verify, so an unasked walk is a truncation, not an empty result.
#[tokio::test]
async fn a_zero_limit_asks_nothing_and_claims_no_completeness() {
    let server = wiremock::MockServer::start().await;
    let paths = sandbox("search-zero");
    let ops = mocked_ops(&server, &paths).await;
    let report = ops
        .search(None, &ask("f", "/", true, false, 0))
        .await
        .expect("zero cap");
    assert!(report.entries.is_empty());
    assert_eq!(report.seen, 0, "a zero cap never asked");
    assert!(report.truncated);
    assert_eq!(report.reason, Some("limit"));
    assert!(
        server
            .received_requests()
            .await
            .expect("requests")
            .is_empty(),
        "a zero cap costs no wire call"
    );
    cleanup(&paths);
}

// A refused search is the typed Server error with the errno carried, not an empty
// result set: silence would read as "nothing matched".
#[tokio::test]
async fn a_refused_search_is_a_typed_server_error() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/search"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"errno": 2})))
        .mount(&server)
        .await;
    let paths = sandbox("search-refused");
    let ops = mocked_ops(&server, &paths).await;

    let error = ops
        .search(None, &ask("f", "/", true, false, 100))
        .await
        .unwrap_err();
    assert_eq!(error.kind(), "Server");
    assert!(error.to_string().contains("api/search"), "{error}");
    match error {
        TeraBoxError::Server { errno, .. } => assert_eq!(errno, 2),
        other => panic!("expected Server, got {other:?}"),
    }
    cleanup(&paths);
}

/// The freq-control refusal is a throttle, not a mystery, and the client got tired first:
/// `errno 31034` is retried three times, and only a refusal that outlives the waits reaches the
/// user — as `RateLimited`, never as an "unmapped" response the message then contradicts.
#[tokio::test]
async fn a_rate_limited_search_says_wait_and_retry() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/search"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"errno": 31034})))
        .expect(4)
        .mount(&server)
        .await;
    let paths = sandbox("search-throttled");
    let ops = mocked_ops(&server, &paths).await;

    let error = ops
        .search(None, &ask("f", "/", true, false, 100))
        .await
        .unwrap_err();
    match &error {
        TeraBoxError::RateLimited {
            endpoint,
            errno,
            waited_secs,
            retry_after_secs,
        } => {
            assert_eq!(endpoint, "api/search", "named from the request it rode");
            assert_eq!(*errno, 31034);
            // The test schedule is milliseconds, so the seconds it reports are the schedule's
            // rounding, not a claim about production; the production figures are pinned below.
            assert_eq!(*waited_secs, 0);
            assert_eq!(
                *retry_after_secs, None,
                "this refusal carries no server figure"
            );
        }
        other => panic!("expected RateLimited, got {other:?}"),
    }
    assert_eq!(error.kind(), "RateLimited");
    let text = error.to_string();
    assert!(text.contains("api/search"), "{text}");
    assert!(text.contains("rate-limited"), "{text}");
    assert!(
        !text.contains("unmapped"),
        "a known code must not read as an unmapped response: {text}"
    );
    assert!(
        error
            .hint()
            .is_some_and(|h| h.contains("minute") && h.contains("~60s")),
        "the hint carries the measured window, not a vague wait: {:?}",
        error.hint()
    );
    cleanup(&paths);
}

/// The refusal the retries outlast is the whole point of the retries: a burst that costs the
/// server a moment answers the walk, with the waits said out loud rather than eaten.
#[tokio::test]
async fn a_throttled_page_is_retried_and_the_walk_survives() {
    use crate::progress::{Event, Reporter};
    use std::sync::{Arc, Mutex};
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    // Page 1 refuses once, then answers; page 2 answers. Wiremock serves the higher-priority
    // refusal for the first ask only, so the walk sees exactly one throttle.
    Mock::given(method("GET"))
        .and(path("/api/search"))
        .and(query_param("page", "1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"errno": 31034})))
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/search"))
        .and(query_param("page", "1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(search_page(0, 2, 1)))
        .with_priority(2)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/search"))
        .respond_with(ResponseTemplate::new(200).set_body_json(search_page(2, 1, 0)))
        .mount(&server)
        .await;
    let paths = sandbox("search-retried");
    let ops = mocked_ops(&server, &paths).await;
    let spoken: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&spoken);
    let reporter: Reporter = Arc::new(move |event| {
        if let Event::Note { message } = event {
            seen.lock().expect("waits").push(message);
        }
    });

    let report = ops
        .search_with_progress(None, &ask("f", "/", true, false, 100), &reporter)
        .await
        .expect("the retry answered the page");
    assert_eq!(report.entries.len(), 3, "both pages, after one wait");
    let spoken = spoken.lock().expect("waits");
    assert_eq!(spoken.len(), 1, "one wait, said once: {spoken:?}");
    assert!(spoken[0].contains("api/search"), "{}", spoken[0]);
    assert!(spoken[0].contains("retry 1 of 3"), "{}", spoken[0]);
    // One refusal, counted once for its three waits, and the pace it leaves behind.
    assert_eq!(ops.wire().refusals(), 1, "three waits are one refusal");
    assert!(
        ops.wire().take_wait_sentences().is_empty(),
        "the face drained what had been said"
    );
    assert_eq!(report.pages, 2, "both pages asked, one of them twice");
    assert_eq!(report.stopped_by, None, "the walk was never stopped short");
    cleanup(&paths);
}

/// Every endpoint gets the same treatment, because the refusal is about the account: the
/// listing rides the same `get_json`, so a throttled `ls` is a throttle and not an unmapped
/// response either.
#[tokio::test]
async fn a_throttled_listing_is_named_as_a_throttle_too() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/list"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"errno": 31034})))
        .expect(4)
        .mount(&server)
        .await;
    let paths = sandbox("list-throttled");
    let ops = mocked_ops(&server, &paths).await;

    let error = ops.list(None, "/", 100).await.unwrap_err();
    match &error {
        TeraBoxError::RateLimited { endpoint, .. } => {
            assert_eq!(endpoint, "api/list", "named from its own request")
        }
        other => panic!("expected RateLimited, got {other:?}"),
    }
    cleanup(&paths);
}

/// Every page after the first goes out a pace later, refused or not — the burst a deep walk
/// causes is paid for by the *next* command — and the pace doubles on each refusal the run
/// survives, so a walk that keeps being refused stops asking at the speed it was told is fast.
#[tokio::test]
async fn a_walk_paces_every_page_and_grows_its_pace_on_refusal() {
    use std::time::{Duration, Instant};
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    /// A schedule long enough that the suite can see the pace in it, at a fifth of the real
    /// one so the test costs under a second.
    static PACED: &[Duration] = &[
        Duration::from_millis(200),
        Duration::from_millis(200),
        Duration::from_millis(200),
    ];

    async fn run(refused: bool, name: &str) -> (Duration, usize) {
        let server = MockServer::start().await;
        if refused {
            Mock::given(method("GET"))
                .and(path("/api/search"))
                .and(query_param("page", "1"))
                .respond_with(
                    ResponseTemplate::new(200).set_body_json(serde_json::json!({"errno": 31034})),
                )
                .up_to_n_times(1)
                .with_priority(1)
                .mount(&server)
                .await;
        }
        Mock::given(method("GET"))
            .and(path("/api/search"))
            .and(query_param("page", "1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(search_page(0, 2, 1)))
            .with_priority(2)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/search"))
            .respond_with(ResponseTemplate::new(200).set_body_json(search_page(2, 1, 0)))
            .mount(&server)
            .await;
        let paths = sandbox(name);
        let ops = mocked_ops_with_waits(&server, &paths, PACED).await;
        let started = Instant::now();
        let report = ops
            .search(None, &ask("f", "/", true, false, 100))
            .await
            .expect("two pages");
        assert_eq!(report.entries.len(), 3);
        let elapsed = started.elapsed();
        cleanup(&paths);
        (elapsed, ops.wire().refusals())
    }

    // A walk that was never refused still pays one pace between its two pages, so the figure it
    // costs is the base pace and not the base pace plus a wait.
    let (healthy, refusals) = run(false, "search-paced-healthy").await;
    assert_eq!(refusals, 0);
    assert!(
        healthy >= Duration::from_millis(200),
        "a healthy walk still paces its pages: {healthy:?}"
    );

    // A refusal costs its wait and leaves a doubled pace behind it: one wait (200 ms) plus a
    // page asked 400 ms later, so an escalated walk is strictly the more expensive one.
    let (throttled, refusals) = run(true, "search-paced-refused").await;
    assert_eq!(refusals, 1, "three waits, one refusal");
    assert!(
        throttled >= Duration::from_millis(600),
        "a refusal costs its wait and a doubled pace: {throttled:?} vs healthy {healthy:?}"
    );
}

/// A refusal that arrives mid-walk stops the walk without throwing away the pages it paid for:
/// the answer is short, it says so, and it says what stopped it. Only a refusal on the first
/// page — nothing in hand — is allowed to be a failure.
#[tokio::test]
async fn a_refusal_mid_walk_keeps_the_pages_it_paid_for() {
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/search"))
        .and(query_param("page", "1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(search_page(0, 2, 1)))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/search"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"errno": 31034})))
        .expect(4)
        .mount(&server)
        .await;
    let paths = sandbox("search-refused-midwalk");
    let ops = mocked_ops(&server, &paths).await;

    let report = ops
        .search(None, &ask("f", "/", true, false, 100))
        .await
        .expect("a short answer is still an answer");
    assert_eq!(report.entries.len(), 2, "page 1, whole");
    assert!(report.truncated);
    assert_eq!(report.reason, Some("rate-limited"));
    assert_eq!(report.pages, 2, "the refused page is the one it stopped on");
    assert_eq!(report.seen, 2);
    let stopped = report.stopped_by.as_deref().expect("names what stopped it");
    assert!(stopped.contains("api/search"), "{stopped}");
    assert!(stopped.contains("31034"), "{stopped}");
    // The refusal the walk survived is the wire's own news, not an error the caller has to
    // reconstruct from the reason string.
    assert!(
        serde_json::to_value(&report).expect("json")["stopped_by"]
            .as_str()
            .is_some(),
        "the stop rides the --json face"
    );
    cleanup(&paths);
}

/// The production schedule is the promise the message makes — 1 s, 2 s, 4 s, seven seconds of
/// patience before the user is told to wait. Pinned as constants because the tests above run on
/// a shortened clock and could not notice a change to the real one.
#[test]
fn the_wait_schedule_is_seven_seconds_of_patience() {
    use std::time::Duration;
    assert_eq!(
        crate::wire::RATE_LIMIT_WAITS,
        [
            Duration::from_secs(1),
            Duration::from_secs(2),
            Duration::from_secs(4)
        ]
    );
    let total: u64 = crate::wire::RATE_LIMIT_WAITS
        .iter()
        .map(|w| w.as_secs())
        .sum();
    assert_eq!(total, 7);
    assert_eq!(crate::wire::FREQ_CONTROL, [31034]);
    // The pace escalation the docs promise: 1 s, 2 s, 4 s, 8 s, then capped.
    assert_eq!(crate::wire::PACE_ESCALATION_STEPS, 3);
}

// Defensive stop: an empty page ends the walk even when has_more still claims another
// page — the list is believed over the flag, and the report does not call that a
// truncation, because the server named nothing more to ask for.
#[tokio::test]
async fn an_empty_page_ends_the_walk_even_if_has_more_lies() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[derive(Clone)]
    struct Lying;
    impl wiremock::Respond for Lying {
        fn respond(&self, request: &wiremock::Request) -> wiremock::ResponseTemplate {
            let body = match search_page_number(request) {
                1 => search_page(0, 2, 1),
                _ => search_page(0, 0, 1),
            };
            ResponseTemplate::new(200).set_body_json(body)
        }
    }

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/search"))
        .respond_with(Lying)
        .mount(&server)
        .await;
    let paths = sandbox("search-lying");
    let ops = mocked_ops(&server, &paths).await;

    let report = ops
        .search(None, &ask("f", "/", true, false, 100))
        .await
        .expect("walk");
    assert_eq!(report.entries.len(), 2);
    assert_eq!(report.seen, 2, "the empty page named nothing to count");
    assert!(!report.truncated);
    assert_eq!(
        search_requests(&server).await.len(),
        2,
        "no third page against an empty answer"
    );
    cleanup(&paths);
}

// The folders-only filter is client-side: the same wire question is asked either way,
// and only directories survive into the report. Pinning identical queries keeps the
// filter from growing an unconfirmed server param.
#[tokio::test]
async fn a_folders_only_search_keeps_only_directories() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/search"))
        .respond_with(ResponseTemplate::new(200).set_body_json(search_mixed_page(2, 3, 0)))
        .expect(2)
        .mount(&server)
        .await;
    let paths = sandbox("search-folders");
    let ops = mocked_ops(&server, &paths).await;

    let plain = ops
        .search(None, &ask("d", "/", true, false, 100))
        .await
        .expect("plain");
    assert_eq!(
        plain.entries.len(),
        5,
        "the unfiltered answer keeps files too"
    );

    let report = ops
        .search(None, &ask("d", "/", true, true, 100))
        .await
        .expect("folders");
    assert_eq!(report.entries.len(), 2);
    assert_eq!(report.seen, 5);
    assert!(report.entries.iter().all(|e| e.is_dir));
    assert_eq!(report.entries[0].name, "d0");
    assert_eq!(report.entries[1].name, "d1");
    assert!(
        !report.truncated,
        "the server said no more, and every folder was kept"
    );
    assert_eq!(report.reason, None);

    let seen = search_requests(&server).await;
    let query = |r: &wiremock::Request| {
        let mut pairs: Vec<(String, String)> = r
            .url
            .query_pairs()
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        pairs.sort();
        pairs
    };
    assert_eq!(
        query(&seen[0]),
        query(&seen[1]),
        "the filter adds no wire param"
    );
    cleanup(&paths);
}

// A file-only first page is not the end of the answer: the walk keeps asking, and the
// limit counts kept folders, not raw entries — filtering after the cap would claim a
// completeness it never verified.
#[tokio::test]
async fn a_folders_only_search_pages_past_file_only_pages() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[derive(Clone)]
    struct FilesThenFolders;
    impl wiremock::Respond for FilesThenFolders {
        fn respond(&self, request: &wiremock::Request) -> wiremock::ResponseTemplate {
            let body = match search_page_number(request) {
                1 => search_page(0, 3, 1),
                2 => search_mixed_page(3, 2, 0),
                _ => search_page(0, 0, 0),
            };
            ResponseTemplate::new(200).set_body_json(body)
        }
    }

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/search"))
        .respond_with(FilesThenFolders)
        .mount(&server)
        .await;
    let paths = sandbox("search-folders-paging");
    let ops = mocked_ops(&server, &paths).await;

    let capped = ops
        .search(None, &ask("f", "/", true, true, 2))
        .await
        .expect("capped");
    assert_eq!(
        capped.entries.len(),
        2,
        "the limit counts folders, not raw entries"
    );
    assert_eq!(capped.seen, 8, "3 entries on page 1, 5 on page 2");
    assert!(capped.entries.iter().all(|e| e.is_dir));
    assert!(
        capped.truncated,
        "a third folder on the cut page was left behind"
    );
    assert_eq!(capped.reason, Some("limit"));
    let seen = search_requests(&server).await;
    let pages: Vec<u32> = seen.iter().map(search_page_number).collect();
    assert_eq!(
        pages,
        [1, 2],
        "the file-only page cost a request, not the walk"
    );

    let whole = ops
        .search(None, &ask("f", "/", true, true, 100))
        .await
        .expect("whole");
    assert_eq!(whole.entries.len(), 3);
    assert_eq!(whole.seen, 8);
    assert!(whole.entries.iter().all(|e| e.is_dir));
    assert!(
        !whole.truncated,
        "the server ran out, and every folder was kept"
    );
    cleanup(&paths);
}

// The budget still bounds a folders-only walk, and the report still names it: thirty
// folder-sparse pages that never fill the limit must not render as "that's all".
#[tokio::test]
async fn a_folders_only_search_still_names_the_page_cap() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[derive(Clone)]
    struct FolderSparse;
    impl wiremock::Respond for FolderSparse {
        fn respond(&self, request: &wiremock::Request) -> wiremock::ResponseTemplate {
            let page = search_page_number(request);
            let mut body = search_mixed_page(1, super::SEARCH_PAGE_SIZE as usize - 1, 1);
            // Distinct paths per page: the walk dedupes by path, so serving the same
            // page thirty times would test the dedupe, not the folder-sparse cap.
            for item in body["list"].as_array_mut().expect("a list") {
                let path = item["path"].as_str().expect("a path").to_string();
                item["path"] = serde_json::json!(format!("/page{page}{path}"));
            }
            ResponseTemplate::new(200).set_body_json(body)
        }
    }

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/search"))
        .respond_with(FolderSparse)
        .mount(&server)
        .await;
    let paths = sandbox("search-folders-cap");
    let ops = mocked_ops(&server, &paths).await;

    let report = ops
        .search(None, &ask("d", "/", true, true, 5000))
        .await
        .expect("capped walk");
    assert_eq!(
        report.entries.len(),
        super::SEARCH_MAX_PAGES as usize,
        "one folder per page"
    );
    assert_eq!(
        report.seen,
        super::SEARCH_MAX_PAGES as usize * super::SEARCH_PAGE_SIZE as usize,
        "every entry of every sparse page was asked past"
    );
    assert!(report.entries.iter().all(|e| e.is_dir));
    assert!(report.truncated);
    assert_eq!(report.reason, Some("page-cap"));
    let seen = search_requests(&server).await;
    let pages: Vec<u32> = seen.iter().map(search_page_number).collect();
    assert_eq!(pages, (1..=super::SEARCH_MAX_PAGES).collect::<Vec<_>>());
    cleanup(&paths);
}

// seen counts what was asked, not what was kept: a folders-only walk over a mixed
// page sees every file it filters out, so a folder-less answer can name the count
// instead of claiming an absence it did not verify.
#[tokio::test]
async fn a_folders_only_search_sees_the_files_it_filters_out() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/search"))
        .respond_with(ResponseTemplate::new(200).set_body_json(search_mixed_page(2, 3, 0)))
        .mount(&server)
        .await;
    let paths = sandbox("search-seen-filter");
    let ops = mocked_ops(&server, &paths).await;

    let report = ops
        .search(None, &ask("d", "/", true, true, 100))
        .await
        .expect("folders");
    assert_eq!(report.entries.len(), 2, "only the folders are kept");
    assert_eq!(
        report.seen, 5,
        "the three filtered files were still asked past"
    );
    assert!(!report.truncated);
    cleanup(&paths);
}

// Unstable pagination (live-observed) can serve the same entry on two pages: the
// repeat counts toward seen — the server returned it — but dedupe by path keeps
// one row, so a shifting walk never paints a double.
#[tokio::test]
async fn a_repeated_entry_across_pages_is_kept_once_but_counts_as_seen() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[derive(Clone)]
    struct Overlap;
    impl wiremock::Respond for Overlap {
        fn respond(&self, request: &wiremock::Request) -> wiremock::ResponseTemplate {
            let body = match search_page_number(request) {
                1 => search_page(0, 2, 1),
                2 => search_page(1, 2, 0),
                _ => search_page(0, 0, 0),
            };
            ResponseTemplate::new(200).set_body_json(body)
        }
    }

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/search"))
        .respond_with(Overlap)
        .mount(&server)
        .await;
    let paths = sandbox("search-dedupe");
    let ops = mocked_ops(&server, &paths).await;

    let report = ops
        .search(None, &ask("f", "/", true, false, 100))
        .await
        .expect("walk");
    let names: Vec<&str> = report.entries.iter().map(|e| e.name.as_str()).collect();
    assert_eq!(
        names,
        ["f0.bin", "f1.bin", "f2.bin"],
        "f1 served on both pages, kept once"
    );
    assert_eq!(report.seen, 4, "both pages counted whole, repeat included");
    assert!(!report.truncated);
    assert_eq!(report.reason, None);
    cleanup(&paths);
}

// ---------------------------------------------------------------------------
// The read cache: what the store may answer, what it still owes, and what it must never claim.
//
// Every one of these asserts a live ask happened or did not, because that is the promise the
// feature is judged on: a mirror, not a substitute. A test that only checked the rows would
// pass while the face quietly stopped asking.
// ---------------------------------------------------------------------------

fn cached_entry(name: &str, is_dir: bool) -> crate::ops::Entry {
    crate::ops::Entry {
        name: name.to_string(),
        path: format!("/Media/{name}"),
        is_dir,
        size: 4,
        mtime: Some(1),
        thumb: None,
        preview: None,
        md5: None,
        fs_id: None,
    }
}

fn ago(secs: u64) -> std::time::SystemTime {
    std::time::SystemTime::now() - std::time::Duration::from_secs(secs)
}

/// One `api/list` answer of the named files, and nothing else.
async fn lister(server: &wiremock::MockServer, names: &[&str]) {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, ResponseTemplate};
    let list: Vec<serde_json::Value> = names
        .iter()
        .map(|n| {
            serde_json::json!({
                "server_filename": n,
                "path": format!("/Media/{n}"),
                "isdir": 0,
                "size": 4,
            })
        })
        .collect();
    Mock::given(method("GET"))
        .and(path("/api/list"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"errno": 0, "list": list})),
        )
        .mount(server)
        .await;
}

/// The refusal the throttle answers with, every time.
async fn throttled(server: &wiremock::MockServer, endpoint: &str) {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, ResponseTemplate};
    Mock::given(method("GET"))
        .and(path(endpoint))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"errno": 31034})))
        .mount(server)
        .await;
}

#[tokio::test]
async fn a_folder_listed_minutes_ago_answers_without_asking() {
    let server = wiremock::MockServer::start().await;
    lister(&server, &["live.bin"]).await;
    let paths = sandbox("cache-fresh");
    let ops = mocked_ops(&server, &paths).await;
    ops.cache().put_at(
        "work",
        "me@work.com",
        "/Media",
        &[cached_entry("cached.bin", false)],
        ago(60),
    );

    let read = ops
        .read_listing(None, "/Media", 200, false)
        .await
        .expect("read");
    assert!(!read.cache.asked, "under ten minutes the ask is not made");
    assert!(
        read.entries.is_empty(),
        "and there is no live answer to show"
    );
    let served = read.cache.cached.expect("the picture was served");
    assert_eq!(served.entries[0].name, "cached.bin");
    assert!(
        served.age_secs < 120,
        "with its age named: {}",
        served.age_secs
    );
    assert!(
        server.received_requests().await.unwrap().is_empty(),
        "the mirror rule's one exception costs no request — and the label says so"
    );
    cleanup(&paths);
}

#[tokio::test]
async fn a_stale_picture_is_served_and_the_ask_is_still_made() {
    let server = wiremock::MockServer::start().await;
    lister(&server, &["new.bin", "kept.bin"]).await;
    let paths = sandbox("cache-stale");
    let ops = mocked_ops(&server, &paths).await;
    ops.cache().put_at(
        "work",
        "me@work.com",
        "/Media",
        &[
            cached_entry("kept.bin", false),
            cached_entry("deleted.bin", false),
        ],
        ago(11 * 60),
    );

    let read = ops
        .read_listing(None, "/Media", 200, false)
        .await
        .expect("read");
    assert!(read.cache.asked, "past ten minutes the live ask is owed");
    let served = read.cache.cached.expect("stale is still served");
    assert_eq!(served.entries.len(), 2, "the picture the user was shown");
    assert_eq!(read.entries.len(), 2, "and the live answer beside it");
    let diff = read.cache.diff.expect("a comparison");
    assert_eq!((diff.added, diff.gone), (1, 1), "+1 · 1 gone");
    assert_eq!(
        server.received_requests().await.unwrap().len(),
        1,
        "a cached answer is followed by the live ask"
    );
    cleanup(&paths);
}

#[tokio::test]
async fn a_month_old_picture_is_not_an_answer() {
    let server = wiremock::MockServer::start().await;
    lister(&server, &["live.bin"]).await;
    let paths = sandbox("cache-expired");
    let ops = mocked_ops(&server, &paths).await;
    ops.cache().put_at(
        "work",
        "me@work.com",
        "/Media",
        &[cached_entry("ancient.bin", false)],
        ago(31 * 24 * 60 * 60),
    );

    let read = ops
        .read_listing(None, "/Media", 200, false)
        .await
        .expect("read");
    assert!(read.cache.cached.is_none(), "past a month it is not served");
    assert!(read.cache.asked, "and the live answer stands alone");
    assert_eq!(read.entries[0].name, "live.bin");
    cleanup(&paths);
}

#[tokio::test]
async fn another_account_is_never_served_this_accounts_picture() {
    let server = wiremock::MockServer::start().await;
    lister(&server, &["mine.bin"]).await;
    let paths = sandbox("cache-scoped");
    let ops = mocked_ops(&server, &paths).await;
    // A second profile, registered and signed in, as `auth switch` would leave it.
    let mut config = Config::load(&paths).expect("config");
    config.upsert("other", "me@other.com");
    config.set_active("other");
    config.save(&paths).expect("save");
    seed_session(&paths, "me@other.com");
    ops.cache().put_at(
        "work",
        "me@work.com",
        "/Media",
        &[cached_entry("someone-elses.bin", false)],
        ago(60),
    );

    let read = ops
        .read_listing(None, "/Media", 200, false)
        .await
        .expect("read");
    assert!(
        read.cache.cached.is_none(),
        "account B is served account A's listing — the defect account-scoped keys exist to kill"
    );
    assert!(read.cache.asked, "so it asked, as it must");
    assert_eq!(read.entries[0].name, "mine.bin");
    cleanup(&paths);
}

#[tokio::test]
async fn a_capped_listing_does_not_make_the_cache_look_shrunk() {
    let server = wiremock::MockServer::start().await;
    lister(&server, &["a.bin", "b.bin", "c.bin"]).await;
    let paths = sandbox("cache-limit");
    let ops = mocked_ops(&server, &paths).await;
    ops.cache().put_at(
        "work",
        "me@work.com",
        "/Media",
        &[
            cached_entry("a.bin", false),
            cached_entry("b.bin", false),
            cached_entry("c.bin", false),
            cached_entry("d.bin", false),
        ],
        ago(11 * 60),
    );

    // A `--limit` cuts BOTH sides of the comparison to the rows the user was actually shown.
    // `c.bin` and `d.bin` sit past the cap on the cached side and must not be counted as "no
    // longer held": a command's own bound is not a fact about the drive, and a diff that
    // compared a full store against a capped answer would say files had gone when nothing had
    // changed except the number asked for.
    let read = ops
        .read_listing(None, "/Media", 2, false)
        .await
        .expect("read");
    let served = read.cache.cached.expect("served");
    assert_eq!(served.entries.len(), 2, "the block is the ask's size");
    assert!(served.truncated, "and says the store held more");
    assert_eq!(read.entries.len(), 2, "the live answer is the same size");
    let diff = read.cache.diff.expect("a comparison");
    assert_eq!(
        (diff.added, diff.gone),
        (0, 0),
        "two rows past the cap are not two rows the drive lost: {diff:?}"
    );
    // And the comparison still bites when the shown prefixes genuinely differ.
    let shifted = [
        cached_entry("d.bin", false),
        cached_entry("a.bin", false),
        cached_entry("b.bin", false),
    ];
    ops.cache()
        .put_at("work", "me@work.com", "/Media", &shifted, ago(11 * 60));
    let read = ops
        .read_listing(None, "/Media", 2, false)
        .await
        .expect("read");
    let diff = read.cache.diff.expect("a comparison");
    assert_eq!(
        (diff.added, diff.gone),
        (1, 1),
        "one row the shown prefix gained, one it lost: {diff:?}"
    );
    cleanup(&paths);
}

#[tokio::test]
async fn a_refused_ask_is_answered_from_the_cache_and_names_the_refusal() {
    let server = wiremock::MockServer::start().await;
    throttled(&server, "/api/list").await;
    let paths = sandbox("cache-refused");
    let ops = mocked_ops(&server, &paths).await;
    ops.cache().put_at(
        "work",
        "me@work.com",
        "/Media",
        &[cached_entry("cached.bin", false)],
        ago(20 * 60),
    );

    let read = ops
        .read_listing(None, "/Media", 200, false)
        .await
        .expect("served");
    assert!(
        read.cache.refusal.is_some(),
        "the refusal is named, not hidden: {:?}",
        read.cache.refusal
    );
    assert!(read.cache.served(), "the cache answered during the lockout");
    assert!(
        read.entries.is_empty(),
        "and never claims to be the live answer"
    );
    assert!(read.cache.served_instead_of_refusal());
    cleanup(&paths);
}

#[tokio::test]
async fn a_refusal_with_nothing_cached_stays_the_failure_it_ever_was() {
    let server = wiremock::MockServer::start().await;
    throttled(&server, "/api/list").await;
    let paths = sandbox("cache-refused-cold");
    let ops = mocked_ops(&server, &paths).await;

    let error = ops
        .read_listing(None, "/Media", 200, false)
        .await
        .unwrap_err();
    assert_eq!(error.kind(), "RateLimited", "nothing to show is exit 10");
    cleanup(&paths);
}

#[tokio::test]
async fn live_skips_the_store_and_overwrites_it() {
    let server = wiremock::MockServer::start().await;
    lister(&server, &["live.bin"]).await;
    let paths = sandbox("cache-live");
    let ops = mocked_ops(&server, &paths).await;
    ops.cache().put_at(
        "work",
        "me@work.com",
        "/Media",
        &[cached_entry("cached.bin", false)],
        ago(60),
    );

    let read = ops
        .read_listing(None, "/Media", 200, true)
        .await
        .expect("read");
    assert!(
        read.cache.cached.is_none(),
        "--live shows nothing from the store"
    );
    assert_eq!(read.entries[0].name, "live.bin");
    assert!(read.cache.asked, "and it asked, whatever the store held");
    // The store now holds what the drive answered, so the next ask is the warm one.
    assert_eq!(
        ops.cache()
            .listing("work", "me@work.com", "/Media")
            .unwrap()
            .entries[0]
            .name,
        "live.bin",
        "the ask overwrote the picture"
    );
    cleanup(&paths);
}

/// The reassignment hole: a profile *name* is the cache key, and `auth login --as NAME --force`
/// moves that name onto a different identity. Without an identity recorded beside each listing,
/// the new account inherits the old one's drive through the no-ask tier — where the label
/// promises the picture is current — and this is reachable through a documented flag.
#[tokio::test]
async fn a_forced_relogin_does_not_hand_the_new_account_the_old_drives_picture() {
    let server = wiremock::MockServer::start().await;
    lister(&server, &["b-in-people.jpg"]).await;
    let paths = sandbox("cache-reassign");
    let ops = mocked_ops(&server, &paths).await;
    // Account A, profile `work`: two folders listed, so the store is warm and young.
    ops.list(None, "/Media", 1000).await.expect("list as A");
    ops.list(None, "/Elsewhere", 1000).await.expect("list as A");
    let warm = ops.cached_listing(None, "/Media").expect("account");
    assert!(
        warm.as_ref().is_some_and(|served| served.fresh()),
        "A's own follow-up read is the no-ask case"
    );

    // `--as work --force` onto account B (`me@media.com`) over the existing profile name `work`.
    let name = ops
        .login_slot("me@media.com", Some("work"), true)
        .expect("reassign slot with force");
    assert_eq!(name, "work");
    seed_session(&paths, "me@media.com");
    ops.register(&name, "me@media.com", false, None)
        .expect("register over the existing name");
    // The read check alone would already keep A's rows off B's screen. `register` goes further
    // and *destroys* them: A's private tree has no business sitting in this install's file under
    // a name that no longer means A. Asking the store to drop whatever mismatches B therefore
    // finds nothing — and that only discriminates if it runs before B's own read overwrites the
    // key A held, which is why `/Elsewhere` (a folder B never asks for) is in the store at all.
    assert_eq!(
        ops.cache().forget_identity("work", "me@media.com"),
        0,
        "the reassignment dropped A's pictures rather than only hiding them"
    );

    let read = ops
        .read_listing(Some("work"), "/Media", 1000, false)
        .await
        .expect("read as B");
    assert!(
        read.cache.cached.is_none(),
        "B was served none of A's folder"
    );
    assert!(read.cache.asked, "and the drive was asked, as it must be");
    assert_eq!(read.entries[0].name, "b-in-people.jpg");
    // B's own picture is now the warm one, under B's identity.
    assert_eq!(
        ops.cache()
            .listing("work", "me@media.com", "/Media")
            .expect("B's own")
            .entries[0]
            .name,
        "b-in-people.jpg"
    );
    assert!(
        ops.cache()
            .listing("work", "me@work.com", "/Media")
            .is_none(),
        "A's identity no longer reads anything under that name"
    );
    cleanup(&paths);
}

/// The read side enforces the same rule even when nothing told the store: a hand-edited
/// `config.toml` moves the name, and the mismatched slot answers to neither identity.
#[tokio::test]
async fn a_store_edited_behind_its_back_still_refuses_the_mismatch() {
    let server = wiremock::MockServer::start().await;
    lister(&server, &["mine.jpg"]).await;
    let paths = sandbox("cache-edit");
    let ops = mocked_ops(&server, &paths).await;
    ops.cache().put(
        "work",
        "me@work.com",
        "/Media",
        &[cached_entry("theirs.jpg", false)],
    );
    // The registry now says `work` is a different account, and the store was never told.
    let mut config = Config::load(&paths).expect("config");
    config.upsert("work", "me@media.com");
    config.save(&paths).expect("save");
    seed_session(&paths, "me@media.com");

    let read = ops
        .read_listing(Some("work"), "/Media", 1000, false)
        .await
        .expect("read");
    assert!(
        read.cache.cached.is_none(),
        "a slot recorded for another identity is never served"
    );
    assert_eq!(
        read.entries[0].name, "mine.jpg",
        "the live ask answers instead"
    );
    cleanup(&paths);
}

#[tokio::test]
async fn a_write_drops_the_folder_it_changed() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, ResponseTemplate};

    let server = wiremock::MockServer::start().await;
    lister(&server, &["a.bin"]).await;
    Mock::given(method("POST"))
        .and(path("/api/filemanager"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"errno": 0})))
        .mount(&server)
        .await;
    let paths = sandbox("cache-invalidate");
    let ops = mocked_ops(&server, &paths).await;
    ops.cache().put(
        "work",
        "me@work.com",
        "/Media",
        &[
            cached_entry("a.bin", false),
            cached_entry("gone.bin", false),
        ],
    );
    ops.cache().put(
        "work",
        "me@work.com",
        "/Elsewhere",
        &[cached_entry("x.bin", false)],
    );

    ops.delete(None, &["/Media/gone.bin".to_string()])
        .await
        .expect("delete");
    assert!(
        ops.cache()
            .listing("work", "me@work.com", "/Media")
            .is_none(),
        "the folder the write touched lost its picture"
    );
    assert!(
        ops.cache()
            .listing("work", "me@work.com", "/Elsewhere")
            .is_some(),
        "and nothing else did"
    );
    cleanup(&paths);
}

#[tokio::test]
async fn a_search_is_answered_from_listings_and_says_how_much_it_saw() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, ResponseTemplate};

    let server = wiremock::MockServer::start().await;
    throttled(&server, "/api/search").await;
    Mock::given(method("GET"))
        .and(path("/api/list"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "errno": 0,
            "list": [{"server_filename": "tax", "path": "/Media/tax", "isdir": 1, "size": 0}]
        })))
        .mount(&server)
        .await;
    let paths = sandbox("cache-derive");
    let ops = mocked_ops(&server, &paths).await;
    // A tree the install has listed — twenty minutes ago, so the ask is still owed to it.
    ops.cache().put_at(
        "work",
        "me@work.com",
        "/Media",
        &[crate::ops::Entry {
            name: "tax".to_string(),
            path: "/Media/tax".to_string(),
            is_dir: true,
            size: 0,
            mtime: Some(1),
            thumb: None,
            preview: None,
            md5: None,
            fs_id: None,
        }],
        ago(20 * 60),
    );
    ops.cache().put_at(
        "work",
        "me@work.com",
        "/Media/tax",
        &[crate::ops::Entry {
            name: "2026.pdf".to_string(),
            path: "/Media/tax/2026.pdf".to_string(),
            is_dir: false,
            size: 9,
            mtime: Some(1),
            thumb: None,
            preview: None,
            md5: None,
            fs_id: None,
        }],
        ago(20 * 60),
    );

    let ask = ask("pdf", "/Media", true, false, 50);
    let derived = ops
        .cached_search(None, &ask)
        .expect("account")
        .expect("derived from listings");
    assert_eq!(derived.entries.len(), 1);
    assert_eq!(
        derived.folders, 2,
        "two listings were read, and that is what it says"
    );
    assert!(derived.complete(), "the scope was fully listed here");
    assert!(
        !derived.fresh(),
        "complete but twenty minutes old: the ask is owed, which is what the refusal below finds"
    );

    // The drive refuses the walk: the derivation is served, labelled, with the refusal named.
    let read = ops
        .read_search(None, &ask, false, &crate::progress::silent())
        .await
        .expect("cache answered during the lockout");
    assert!(read.cache.refusal.is_some(), "the refusal is named");
    assert!(read.cache.served(), "the rows came from the listings");
    let served = read.cache.cached.expect("block");
    assert_eq!(served.folders, 2, "coverage travels with the answer");
    assert_eq!(served.complete, Some(true), "and says what it covers");
    assert!(
        served.entries.iter().all(|e| e.path.contains("/Media")),
        "only rows inside the asked scope"
    );
    assert!(read.report.entries.is_empty(), "no live rows were given");
    cleanup(&paths);
}

#[tokio::test]
async fn a_listed_tree_answers_a_folders_only_search_without_asking() {
    let server = wiremock::MockServer::start().await;
    throttled(&server, "/api/search").await;
    let paths = sandbox("cache-derive-fresh");
    let ops = mocked_ops(&server, &paths).await;
    ops.cache().put(
        "work",
        "me@work.com",
        "/Media",
        &[crate::ops::Entry {
            name: "raw".to_string(),
            path: "/Media/raw".to_string(),
            is_dir: true,
            size: 0,
            mtime: Some(1),
            thumb: None,
            preview: None,
            md5: None,
            fs_id: None,
        }],
    );
    ops.cache().put(
        "work",
        "me@work.com",
        "/Media/raw",
        &[cached_entry("day1.jpg", false)],
    );
    let derived = ops
        .cached_search(None, &ask("raw", "/Media", true, true, 50))
        .expect("account")
        .expect("derived");
    assert!(
        derived.fresh(),
        "young and complete: the one derivation that may stand alone"
    );

    let read = ops
        .read_search(
            None,
            &ask("raw", "/Media", true, true, 50),
            false,
            &crate::progress::silent(),
        )
        .await
        .expect("answer");
    assert!(
        !read.cache.asked,
        "a young, complete derivation needs no ask"
    );
    assert!(read.cache.refusal.is_none(), "and nothing was refused");
    assert_eq!(read.report.pages, 0, "the walk asked for nothing");
    assert!(
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .all(|r| !r.url.path().starts_with("/api/")),
        "no drive ask at all"
    );
    cleanup(&paths);
}

#[tokio::test]
async fn list_surfaces_nonzero_errno_on_http_200_and_never_caches_it() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, ResponseTemplate};

    let server = wiremock::MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/list"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "errno": -9,
            "list": []
        })))
        .mount(&server)
        .await;

    let paths = sandbox("list-errno-200");
    let ops = mocked_ops(&server, &paths).await;

    let err_list = ops
        .list(None, "/Secret", 100)
        .await
        .expect_err("nonzero errno on /api/list must error");
    assert!(
        matches!(err_list, crate::error::TeraBoxError::NoSuchPath(_)),
        "unexpected list error: {err_list:?}"
    );

    let err_read = ops
        .read_listing(None, "/Secret", 100, false)
        .await
        .expect_err("nonzero errno on read_listing must error");
    assert!(
        matches!(err_read, crate::error::TeraBoxError::NoSuchPath(_)),
        "unexpected read_listing error: {err_read:?}"
    );

    assert!(
        ops.cache()
            .listing("work", "me@work.com", "/Secret")
            .is_none(),
        "failed listing must never be cached as an empty folder"
    );
    cleanup(&paths);
}

#[tokio::test]
async fn switching_accounts_clears_previous_account_cookies_and_vip() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, ResponseTemplate};

    #[derive(Clone)]
    struct MemberByCookie;
    impl wiremock::Respond for MemberByCookie {
        fn respond(&self, req: &wiremock::Request) -> ResponseTemplate {
            let cookie = req
                .headers
                .get("cookie")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            let vip = if cookie.contains("ndus=ALT-TOKEN") {
                serde_json::json!({"is_vip": 0, "vip_level": 0})
            } else {
                serde_json::json!({"is_vip": 1, "vip_level": 2})
            };
            ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": { "member_info": vip }
            }))
        }
    }

    let server = wiremock::MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/list"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "errno": 0,
            "list": []
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/rest/2.0/membership/proxy/user"))
        .respond_with(MemberByCookie)
        .mount(&server)
        .await;

    let paths = sandbox("switch-account-isolation");
    let ops = mocked_ops(&server, &paths).await;
    let mut cfg = Config::load(&paths).expect("load config");
    cfg.upsert("alt", "me@alt.com");
    cfg.save(&paths).expect("save config");

    SecretStore::File(paths.session_file.clone())
        .save_session(&StoredSession {
            email: "me@work.com".to_string(),
            cookies: BTreeMap::from([
                ("ndus".to_string(), "WORK-TOKEN".to_string()),
                ("extra_work".to_string(), "STALE".to_string()),
            ]),
            saved_at: 1_700_000_000,
        })
        .expect("seed work");
    SecretStore::File(paths.session_file.clone())
        .save_session(&StoredSession {
            email: "me@alt.com".to_string(),
            cookies: BTreeMap::from([("ndus".to_string(), "ALT-TOKEN".to_string())]),
            saved_at: 1_700_000_000,
        })
        .expect("seed alt");

    ops.list(Some("work"), "/", 10).await.expect("list work");
    assert_eq!(ops.vip_param().await, 2);

    ops.list(Some("alt"), "/", 10).await.expect("list alt");
    assert_eq!(ops.vip_param().await, 0);

    let list_reqs: Vec<_> = server
        .received_requests()
        .await
        .expect("requests")
        .into_iter()
        .filter(|r| r.url.path() == "/api/list")
        .collect();
    assert_eq!(list_reqs.len(), 2);
    let alt_cookie = list_reqs[1]
        .headers
        .get("cookie")
        .and_then(|v| v.to_str().ok())
        .expect("cookie header on alt request");
    assert!(alt_cookie.contains("ndus=ALT-TOKEN"));
    assert!(!alt_cookie.contains("WORK-TOKEN"));
    assert!(!alt_cookie.contains("extra_work"));
    cleanup(&paths);
}

#[test]
fn drive_path_normalizes_double_slashes_and_dot_segments() {
    assert_eq!(crate::ops::drive_path("//a//b/./c/../d/"), "/a/b/d");
    assert_eq!(crate::ops::drive_path("/../../etc"), "/etc");
    assert_eq!(crate::ops::drive_path("///"), "/");
    assert_eq!(crate::ops::drive_path(""), "/");
    assert_eq!(crate::ops::drive_path("foo/bar/"), "/foo/bar");
}

#[test]
fn copy_suffix_detects_timestamps_and_numbered_copies() {
    assert!(super::has_copy_suffix("img_2026_08_12_43_55_33.jpg"));
    assert!(super::has_copy_suffix("img (123)(1).jpg"));
    assert!(super::has_copy_suffix("photo (1).png"));
    assert!(!super::has_copy_suffix("img.jpg"));
    assert!(!super::has_copy_suffix("img (123).jpg"));
}

#[test]
fn find_dupes_keeps_clean_original_first() {
    let mk = |name: &str, size: u64, md5: &str, mtime: u64| super::Entry {
        name: name.to_string(),
        path: format!("/p/{name}"),
        is_dir: false,
        size,
        mtime: Some(mtime),
        thumb: None,
        preview: None,
        md5: Some(md5.to_string()),
        fs_id: None,
    };
    let entries = vec![
        mk("img_2026_08_12_43_55_33.jpg", 500, "aaa", 10),
        mk("img.jpg", 500, "aaa", 20),
        mk("img (123)(1).jpg", 800, "bbb", 10),
        mk("img (123).jpg", 800, "bbb", 20),
        mk("unique.jpg", 800, "ccc", 10),
    ];
    let groups = super::find_dupes(&entries);
    assert_eq!(groups.len(), 2);
    assert_eq!(groups[0].files[0].name, "img (123).jpg");
    assert_eq!(groups[0].files[1].name, "img (123)(1).jpg");
    assert_eq!(groups[1].files[0].name, "img.jpg");
    assert_eq!(groups[1].files[1].name, "img_2026_08_12_43_55_33.jpg");
}

#[tokio::test]
async fn share_save_to_drive_transfers_without_downloading() {
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/shorturlinfo"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "errno": 0, "title": "album", "fcount": 2,
            "sign": "SIGN", "timestamp": 1_700_000_000
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/share/list"))
        .and(query_param("root", "1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "errno": 0, "share_id": "77", "uk": "88",
            "list": [{
                "fs_id": 100, "server_filename": "album", "path": "/album", "size": 0, "isdir": 1
            }]
        })))
        .with_priority(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/share/list"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "errno": 0, "share_id": "77", "uk": "88",
            "list": [
                {"fs_id": 101, "server_filename": "one.bin", "path": "/album/one.bin", "size": 10, "isdir": 0},
                {"fs_id": 102, "server_filename": "two.bin", "path": "/album/two.bin", "size": 20, "isdir": 0}
            ]
        })))
        .with_priority(2)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/list"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "errno": 0, "list": []
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/create"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"errno": 0})))
        .mount(&server)
        .await;
    // Report `/Saved/album/one.bin` as already present and `/Saved/album/two.bin` as missing.
    Mock::given(method("GET"))
        .and(path("/api/filemetas"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "errno": 0,
            "info": [
                {"path": "/Saved/album/one.bin", "errno": 0}
            ]
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/share/transfer"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "errno": 0, "quantity_limit": 20
        })))
        .mount(&server)
        .await;

    let paths = sandbox("share-save-only");
    let ops = mocked_ops(&server, &paths).await;
    let report = ops
        .share_save_to_drive(
            Some("work"),
            "https://1024terabox.com/s/1AbCdEf",
            None,
            Some("/Saved"),
            true,
            &crate::progress::silent(),
            &tokio_util::sync::CancellationToken::new(),
        )
        .await
        .expect("share_save_to_drive succeeds");

    assert_eq!(report.to, "/Saved");
    assert_eq!(report.saved, 1);
    assert_eq!(report.skipped, 1);
    assert_eq!(report.folders, 1);
    assert_eq!(report.paths, vec!["/Saved/album"]);
    assert_eq!(transfer_batch_sizes(&server).await, vec![1]);

    let reqs = server.received_requests().await.expect("requests");
    assert!(
        reqs.iter()
            .all(|r| r.url.path() != "/share/download" && !r.url.path().starts_with("/dl/")),
        "save-only never fetches download links or bytes"
    );
    cleanup(&paths);
}

#[tokio::test]
async fn scan_dupes_finds_duplicates_across_recursive_walk() {
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/list"))
        .and(query_param("dir", "/"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "errno": 0,
            "list": [
                {"server_filename": "Photos", "path": "/Photos", "isdir": 1, "size": 0},
                {"server_filename": "Backup", "path": "/Backup", "isdir": 1, "size": 0},
                {"server_filename": "unique.txt", "path": "/unique.txt", "isdir": 0, "size": 100, "md5": "zzz"}
            ]
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/list"))
        .and(query_param("dir", "/Photos"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "errno": 0,
            "list": [
                {"server_filename": "img.jpg", "path": "/Photos/img.jpg", "isdir": 0, "size": 500, "md5": "AAA", "server_mtime": 10}
            ]
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/list"))
        .and(query_param("dir", "/Backup"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "errno": 0,
            "list": [
                {"server_filename": "img (1).jpg", "path": "/Backup/img (1).jpg", "isdir": 0, "size": 500, "md5": "aaa", "server_mtime": 20}
            ]
        })))
        .mount(&server)
        .await;

    let paths = sandbox("scan-dupes-recursive");
    let ops = mocked_ops(&server, &paths).await;
    let report = ops
        .scan_dupes(
            Some("work"),
            "/",
            true,
            &tokio_util::sync::CancellationToken::new(),
        )
        .await
        .expect("scan_dupes succeeds");

    assert_eq!(report.groups.len(), 1);
    assert_eq!(report.duplicate_files, 1);
    assert_eq!(report.wasted_bytes, 500);
    assert_eq!(report.groups[0].files[0].path, "/Photos/img.jpg");
    assert_eq!(report.groups[0].files[1].path, "/Backup/img (1).jpg");
    cleanup(&paths);
}

#[tokio::test]
async fn drive_walk_splits_short_path_pages_into_100_item_filemetas_batches() {
    use futures::stream::StreamExt;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    let entries: Vec<serde_json::Value> = (0..150)
        .map(|i| {
            serde_json::json!({
                "server_filename": format!("f{i}.JPG"),
                "path": format!("/short/f{i}.JPG"),
                "isdir": 0,
                "size": 100 + i as u64,
            })
        })
        .collect();
    Mock::given(method("GET"))
        .and(path("/api/list"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "errno": 0,
            "list": entries,
        })))
        .mount(&server)
        .await;

    #[derive(Clone)]
    struct CappedFilemetas {
        base_uri: String,
    }
    impl wiremock::Respond for CappedFilemetas {
        fn respond(&self, request: &wiremock::Request) -> wiremock::ResponseTemplate {
            let target = request
                .url
                .query_pairs()
                .find(|(k, _)| k == "target")
                .map(|(_, v)| v.to_string())
                .unwrap_or_default();
            let paths: Vec<String> = serde_json::from_str(&target).unwrap_or_default();
            if paths.len() > 100 {
                return ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "errno": 3
                }));
            }
            let info: Vec<serde_json::Value> = paths
                .iter()
                .enumerate()
                .map(|(idx, p)| {
                    serde_json::json!({
                        "path": p,
                        "dlink": format!("{}/dl/{idx}", self.base_uri),
                        "size": 100,
                    })
                })
                .collect();
            ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "errno": 0,
                "info": info,
            }))
        }
    }

    Mock::given(method("GET"))
        .and(path("/api/filemetas"))
        .respond_with(CappedFilemetas {
            base_uri: server.uri(),
        })
        .mount(&server)
        .await;

    let paths = sandbox("walk-short-100");
    let ops = mocked_ops(&server, &paths).await;
    ops.use_session("me@work.com").expect("use session");

    let items: Vec<crate::drive::Found> = {
        let stream = crate::drive::walk(&ops, "/short", None);
        futures::pin_mut!(stream);
        stream.collect().await
    };
    assert_eq!(items.len(), 150);
    assert!(
        items
            .iter()
            .all(|item| matches!(item, crate::drive::Found::Leaf(_))),
        "expected all 150 leaves, got: {:?}",
        items
            .iter()
            .filter(|i| !matches!(i, crate::drive::Found::Leaf(_)))
            .collect::<Vec<_>>()
    );

    let batch_counts: Vec<usize> = server
        .received_requests()
        .await
        .expect("requests")
        .into_iter()
        .filter(|r| r.url.path() == "/api/filemetas")
        .map(|r| {
            let target = r
                .url
                .query_pairs()
                .find(|(k, _)| k == "target")
                .map(|(_, v)| v.to_string())
                .unwrap_or_default();
            serde_json::from_str::<Vec<String>>(&target)
                .expect("target json")
                .len()
        })
        .collect();
    assert_eq!(batch_counts, vec![100, 50]);
    cleanup(&paths);
}

#[tokio::test]
async fn drive_walk_surfaces_filemetas_batch_failure_reasons() {
    use futures::stream::StreamExt;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    async fn run_case(tag: &str, filemetas_response: ResponseTemplate) -> Vec<crate::drive::Found> {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/list"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "errno": 0,
                "list": [{
                    "server_filename": "a.jpg",
                    "path": "/dir/a.jpg",
                    "isdir": 0,
                    "size": 42,
                }],
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/filemetas"))
            .respond_with(filemetas_response)
            .mount(&server)
            .await;

        let paths = sandbox(tag);
        let ops = mocked_ops(&server, &paths).await;
        ops.use_session("me@work.com").expect("use session");
        let items: Vec<crate::drive::Found> = {
            let stream = crate::drive::walk(&ops, "/dir", None);
            futures::pin_mut!(stream);
            stream.collect().await
        };
        cleanup(&paths);
        items
    }

    let check_reason = |items: &[crate::drive::Found], expected: &str| {
        assert_eq!(items.len(), 1);
        match &items[0] {
            crate::drive::Found::Failure { path, reason } => {
                assert_eq!(path, "/dir/a.jpg");
                assert!(
                    reason.contains(expected),
                    "expected reason to contain {expected:?}, got {reason:?}"
                );
            }
            other => panic!("expected Failure containing {expected:?}, got {other:?}"),
        }
    };

    // 1. errno 3 with no info
    let r1 = run_case(
        "walk-err-3",
        wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({"errno": 3})),
    )
    .await;
    check_reason(&r1, "errno 3");

    // 2. errno -6 with no info
    let r2 = run_case(
        "walk-err-6",
        wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({"errno": -6})),
    )
    .await;
    check_reason(&r2, "session expired");

    // 3. single-file collapsed batch errno 12 with info holding item errno -9
    let r3 = run_case(
        "walk-err-12-item",
        wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "errno": 12,
            "info": [{"errno": -9}]
        })),
    )
    .await;
    check_reason(&r3, "file no longer exists");

    // 3b. collapsed batch errno 12 with empty info array surfaces errno 12
    let r3b = run_case(
        "walk-err-12",
        wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "errno": 12,
            "info": []
        })),
    )
    .await;
    check_reason(&r3b, "errno 12");

    // 4. HTTP 500 non-JSON response
    let r4 = run_case(
        "walk-http-500",
        ResponseTemplate::new(500).set_body_string("<html>500 Internal Server Error</html>"),
    )
    .await;
    check_reason(&r4, "http 500");

    // 5. genuine omission on a healthy batch keeps the original message
    let r5 = run_case(
        "walk-empty-info",
        wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "errno": 0,
            "info": []
        })),
    )
    .await;
    check_reason(&r5, "the link batch answered nothing for this file");
}

#[tokio::test]
async fn drive_walk_skips_filemetas_for_files_already_on_disk() {
    use futures::stream::StreamExt;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/list"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "errno": 0,
            "list": [
                {"server_filename": "done.jpg", "path": "/dir/done.jpg", "isdir": 0, "size": 5},
                {"server_filename": "collision", "path": "/dir/collision", "isdir": 0, "size": 9},
                {"server_filename": "todo.jpg", "path": "/dir/todo.jpg", "isdir": 0, "size": 7}
            ],
        })))
        .mount(&server)
        .await;

    #[derive(Clone)]
    struct EchoLinks(String);
    impl wiremock::Respond for EchoLinks {
        fn respond(&self, request: &wiremock::Request) -> wiremock::ResponseTemplate {
            let target = request
                .url
                .query_pairs()
                .find(|(k, _)| k == "target")
                .map(|(_, v)| v.to_string())
                .unwrap_or_default();
            let paths: Vec<String> = serde_json::from_str(&target).unwrap_or_default();
            let info: Vec<serde_json::Value> = paths
                .iter()
                .map(|p| {
                    serde_json::json!({
                        "path": p,
                        "dlink": format!("{}/dl{p}", self.0),
                        "size": 7,
                    })
                })
                .collect();
            ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "errno": 0,
                "info": info,
            }))
        }
    }

    Mock::given(method("GET"))
        .and(path("/api/filemetas"))
        .respond_with(EchoLinks(server.uri()))
        .mount(&server)
        .await;

    let paths = sandbox("walk-skip-disk");
    let local_root = paths.state_dir.join("out");
    std::fs::create_dir_all(local_root.join("collision")).unwrap();
    std::fs::write(local_root.join("done.jpg"), b"12345").unwrap();

    let ops = mocked_ops(&server, &paths).await;
    ops.use_session("me@work.com").expect("use session");

    let items: Vec<crate::drive::Found> = {
        let stream = crate::drive::walk_into(&ops, "/dir", None, Some(&local_root), false);
        futures::pin_mut!(stream);
        stream.collect().await
    };
    assert_eq!(items.len(), 3);
    assert!(matches!(
        &items[0],
        crate::drive::Found::Complete { path, bytes: 5, .. } if path == "/dir/done.jpg"
    ));
    assert!(matches!(
        &items[1],
        crate::drive::Found::Leaf(job) if job.path == "/dir/collision"
    ));
    assert!(matches!(
        &items[2],
        crate::drive::Found::Leaf(job) if job.path == "/dir/todo.jpg"
    ));

    let asked_paths: Vec<Vec<String>> = server
        .received_requests()
        .await
        .expect("requests")
        .into_iter()
        .filter(|r| r.url.path() == "/api/filemetas")
        .map(|r| {
            let t = r
                .url
                .query_pairs()
                .find(|(k, _)| k == "target")
                .map(|(_, v)| v.to_string())
                .unwrap_or_default();
            serde_json::from_str(&t).unwrap()
        })
        .collect();
    assert_eq!(
        asked_paths,
        vec![vec![
            "/dir/collision".to_string(),
            "/dir/todo.jpg".to_string()
        ]]
    );

    // With force = true, all 3 files must be asked.
    let forced: Vec<crate::drive::Found> = {
        let stream = crate::drive::walk_into(&ops, "/dir", None, Some(&local_root), true);
        futures::pin_mut!(stream);
        stream.collect().await
    };
    assert!(
        forced
            .iter()
            .all(|i| matches!(i, crate::drive::Found::Leaf(_))),
        "force=true resolves every leaf"
    );
    let last_asked: Vec<String> = server
        .received_requests()
        .await
        .expect("requests")
        .into_iter()
        .filter(|r| r.url.path() == "/api/filemetas")
        .last()
        .map(|r| {
            let t = r
                .url
                .query_pairs()
                .find(|(k, _)| k == "target")
                .map(|(_, v)| v.to_string())
                .unwrap_or_default();
            serde_json::from_str(&t).unwrap()
        })
        .unwrap();
    assert_eq!(last_asked.len(), 3);
    cleanup(&paths);
}

#[tokio::test]
async fn drive_walk_bisects_errno_12_batch_so_one_missing_file_does_not_cost_siblings() {
    use futures::stream::StreamExt;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    let list: Vec<serde_json::Value> = (0..5)
        .map(|i| {
            serde_json::json!({
                "server_filename": format!("f{i}.jpg"),
                "path": format!("/dir/f{i}.jpg"),
                "isdir": 0,
                "size": 10,
            })
        })
        .collect();
    Mock::given(method("GET"))
        .and(path("/api/list"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "errno": 0,
            "list": list,
        })))
        .mount(&server)
        .await;

    #[derive(Clone)]
    struct PoisonOne(String);
    impl wiremock::Respond for PoisonOne {
        fn respond(&self, request: &wiremock::Request) -> wiremock::ResponseTemplate {
            let target = request
                .url
                .query_pairs()
                .find(|(k, _)| k == "target")
                .map(|(_, v)| v.to_string())
                .unwrap_or_default();
            let paths: Vec<String> = serde_json::from_str(&target).unwrap_or_default();
            if paths.iter().any(|p| p == "/dir/f2.jpg") {
                return ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "errno": 12,
                    "info": [{"errno": -9}],
                }));
            }
            let info: Vec<serde_json::Value> = paths
                .iter()
                .map(|p| {
                    serde_json::json!({
                        "path": p,
                        "dlink": format!("{}/dl{p}", self.0),
                        "size": 10,
                    })
                })
                .collect();
            ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "errno": 0,
                "info": info,
            }))
        }
    }

    Mock::given(method("GET"))
        .and(path("/api/filemetas"))
        .respond_with(PoisonOne(server.uri()))
        .mount(&server)
        .await;

    let paths = sandbox("walk-bisect-12");
    let ops = mocked_ops(&server, &paths).await;
    ops.use_session("me@work.com").expect("use session");

    let items: Vec<crate::drive::Found> = {
        let stream = crate::drive::walk(&ops, "/dir", None);
        futures::pin_mut!(stream);
        stream.collect().await
    };
    assert_eq!(items.len(), 5);
    for (idx, item) in items.iter().enumerate() {
        if idx == 2 {
            match item {
                crate::drive::Found::Failure { path, reason } => {
                    assert_eq!(path, "/dir/f2.jpg");
                    assert!(reason.contains("file no longer exists"), "got {reason}");
                }
                other => panic!("expected f2 failure, got {other:?}"),
            }
        } else {
            assert!(
                matches!(item, crate::drive::Found::Leaf(job) if job.path == format!("/dir/f{idx}.jpg")),
                "sibling f{idx} must succeed, got {item:?}"
            );
        }
    }
    cleanup(&paths);
}

#[tokio::test]
async fn drive_walk_retries_transient_filemetas_errors() {
    use futures::stream::StreamExt;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/list"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "errno": 0,
            "list": [{
                "server_filename": "a.jpg",
                "path": "/dir/a.jpg",
                "isdir": 0,
                "size": 10,
            }],
        })))
        .mount(&server)
        .await;

    #[derive(Clone)]
    struct FlakyOnce(Arc<AtomicUsize>, String);
    impl wiremock::Respond for FlakyOnce {
        fn respond(&self, _request: &wiremock::Request) -> ResponseTemplate {
            if self.0.fetch_add(1, Ordering::Relaxed) == 0 {
                ResponseTemplate::new(503).set_body_string("upstream unavailable")
            } else {
                ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "errno": 0,
                    "info": [{
                        "path": "/dir/a.jpg",
                        "dlink": format!("{}/dl/a.jpg", self.1),
                        "size": 10,
                    }],
                }))
            }
        }
    }

    let hits = Arc::new(AtomicUsize::new(0));
    Mock::given(method("GET"))
        .and(path("/api/filemetas"))
        .respond_with(FlakyOnce(hits.clone(), server.uri()))
        .mount(&server)
        .await;

    let paths = sandbox("walk-retry-503");
    let ops = mocked_ops(&server, &paths).await;
    ops.use_session("me@work.com").expect("use session");

    let items: Vec<crate::drive::Found> = {
        let stream = crate::drive::walk(&ops, "/dir", None);
        futures::pin_mut!(stream);
        stream.collect().await
    };
    assert_eq!(items.len(), 1);
    assert!(matches!(&items[0], crate::drive::Found::Leaf(_)));
    assert_eq!(hits.load(Ordering::Relaxed), 2);
    cleanup(&paths);
}

#[tokio::test]
async fn transfers_inventory_and_prune_include_unfinished_uploads() {
    let paths = sandbox("transfers-unified");
    std::fs::create_dir_all(paths.state_dir.join("transfers")).unwrap();
    std::fs::create_dir_all(paths.state_dir.join("uploads")).unwrap();

    // Seed an incomplete download.
    let dl_target = paths.state_dir.join("out.bin");
    std::fs::write(paths.state_dir.join("transfers/dl1234.part"), b"abc").unwrap();
    std::fs::write(
        paths.state_dir.join("transfers/dl1234.json"),
        serde_json::json!({
            "target": dl_target.display().to_string(),
            "size": 100,
        })
        .to_string(),
    )
    .unwrap();

    // Seed an incomplete upload pointing to an existing local file of matching length.
    let up_local = paths.state_dir.join("up.bin");
    std::fs::write(&up_local, vec![7u8; 2048]).unwrap();
    let up_mtime = std::fs::metadata(&up_local)
        .unwrap()
        .modified()
        .unwrap()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    std::fs::write(
        paths.state_dir.join("uploads/up5678.json"),
        serde_json::json!({
            "local": up_local.display().to_string(),
            "target": "/drive/up.bin",
            "size": 2048,
            "mtime": up_mtime,
            "upload_id": "U1",
            "block_size": 4 * 1024 * 1024,
            "landed": {},
        })
        .to_string(),
    )
    .unwrap();

    let ops = ops_in(&paths).await;
    let jobs = ops.transfers();
    assert_eq!(jobs.len(), 2);
    assert!(
        jobs.iter()
            .any(|j| { j.key == "dl1234" && j.direction == crate::transfer::Direction::Download })
    );
    assert!(jobs.iter().any(|j| {
        j.key == "upload:up5678"
            && j.direction == crate::transfer::Direction::Upload
            && j.state == crate::transfer::State::Resumable
    }));

    let plan = ops.transfers_prune_plan(std::time::Duration::ZERO, false);
    assert_eq!(plan.removed.len(), 2);
    let keys: Vec<String> = plan.removed.iter().map(|j| j.key.clone()).collect();
    ops.transfers_prune(&keys).unwrap();
    assert!(ops.transfers().is_empty());
    cleanup(&paths);
}

#[tokio::test]
async fn plan_get_drive_file_classifies_states_without_minting_dlink() {
    use super::dry_run::{DryRunAction, DryRunDirection};
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/filemetas"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "errno": 0,
            "info": [{"path": "/item.bin", "isdir": 0, "size": 100}]
        })))
        .mount(&server)
        .await;

    let paths = sandbox("dry-get-file");
    let ops = mocked_ops(&server, &paths).await;
    let out_dir = paths.state_dir.join("out");
    let cancel = tokio_util::sync::CancellationToken::new();

    // Missing destination dir & missing file => Transfer + folder in folders_to_create, dir not created.
    let rep = ops
        .plan_get(
            None,
            "/item.bin",
            None,
            &Fetch {
                to: Some(out_dir.clone()),
                ..Default::default()
            },
            &cancel,
        )
        .await
        .expect("plan transfer");
    assert_eq!(rep.direction, DryRunDirection::Download);
    assert_eq!(rep.kind, Kind::File);
    assert_eq!(rep.transfer_files, 1);
    assert_eq!(rep.transfer_bytes, 100);
    assert_eq!(rep.folders_to_create, vec![out_dir.display().to_string()]);
    assert_eq!(rep.items[0].action, DryRunAction::Transfer);
    assert!(
        !out_dir.exists(),
        "plan_get must not create destination dir"
    );

    // Existing file without force => Skip using local size.
    std::fs::create_dir_all(&out_dir).unwrap();
    std::fs::write(out_dir.join("item.bin"), b"1234567").unwrap();
    let rep_skip = ops
        .plan_get(
            None,
            "/item.bin",
            None,
            &Fetch {
                to: Some(out_dir.clone()),
                ..Default::default()
            },
            &cancel,
        )
        .await
        .expect("plan skip");
    assert_eq!(rep_skip.skipped_files, 1);
    assert_eq!(rep_skip.skipped_bytes, 7);
    assert_eq!(rep_skip.items[0].action, DryRunAction::Skip);

    // Existing file with force => Overwrite using remote size.
    let rep_force = ops
        .plan_get(
            None,
            "/item.bin",
            None,
            &Fetch {
                to: Some(out_dir.clone()),
                force: true,
                ..Default::default()
            },
            &cancel,
        )
        .await
        .expect("plan overwrite");
    assert_eq!(rep_force.transfer_files, 1);
    assert_eq!(rep_force.transfer_bytes, 100);
    assert_eq!(rep_force.items[0].action, DryRunAction::Overwrite);

    // Directory collision at target => Collision.
    std::fs::remove_file(out_dir.join("item.bin")).unwrap();
    std::fs::create_dir_all(out_dir.join("item.bin")).unwrap();
    let rep_col = ops
        .plan_get(
            None,
            "/item.bin",
            None,
            &Fetch {
                to: Some(out_dir.clone()),
                force: true,
                ..Default::default()
            },
            &cancel,
        )
        .await
        .expect("plan collision");
    assert_eq!(rep_col.collisions, 1);
    assert_eq!(rep_col.items[0].action, DryRunAction::Collision);

    let seen = server.received_requests().await.expect("requests");
    assert!(!seen.is_empty());
    assert!(
        seen.iter()
            .all(|r| !r.url.query_pairs().any(|(k, _)| k == "dlink")),
        "dry-run filemetas probe must not ask for dlink=1"
    );
    cleanup(&paths);
}

#[tokio::test]
async fn plan_get_drive_folder_walks_listings_without_child_filemetas_or_mkdir() {
    use super::dry_run::DryRunAction;
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/filemetas"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "errno": 0,
            "info": [{"path": "/Media", "isdir": 1, "size": 0}]
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/list"))
        .and(query_param("dir", "/Media"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "errno": 0,
            "list": [
                {"server_filename": "done.jpg", "path": "/Media/done.jpg", "isdir": 0, "size": 50},
                {"server_filename": "todo.jpg", "path": "/Media/todo.jpg", "isdir": 0, "size": 80},
                {"server_filename": "sub", "path": "/Media/sub", "isdir": 1, "size": 0},
            ]
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/list"))
        .and(query_param("dir", "/Media/sub"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "errno": 0,
            "list": [
                {"server_filename": "deep.jpg", "path": "/Media/sub/deep.jpg", "isdir": 0, "size": 30},
                {"server_filename": "nested", "path": "/Media/sub/nested", "isdir": 1, "size": 0},
            ]
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/list"))
        .and(query_param("dir", "/Media/sub/nested"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "errno": 0,
            "list": [
                {"server_filename": "too_deep.jpg", "path": "/Media/sub/nested/too_deep.jpg", "isdir": 0, "size": 999},
            ]
        })))
        .mount(&server)
        .await;

    let paths = sandbox("dry-get-folder");
    let ops = mocked_ops(&server, &paths).await;
    let out_base = paths.state_dir.join("downloads");
    let local_root = out_base.join("Media");
    std::fs::create_dir_all(&local_root).unwrap();
    std::fs::write(local_root.join("done.jpg"), b"12345").unwrap();

    // depth = 1 lists `/Media` (depth 0) and `/Media/sub` (depth 1), without descending into `/Media/sub/nested`.
    let rep = ops
        .plan_get(
            None,
            "/Media",
            None,
            &Fetch {
                to: Some(out_base),
                recursive: true,
                depth: Some(1),
                ..Default::default()
            },
            &tokio_util::sync::CancellationToken::new(),
        )
        .await
        .expect("plan folder");

    assert_eq!(rep.kind, Kind::Folder);
    assert_eq!(rep.destination, local_root.display().to_string());
    assert_eq!(rep.transfer_files, 2);
    assert_eq!(rep.transfer_bytes, 110);
    assert_eq!(rep.skipped_files, 1);
    assert_eq!(rep.skipped_bytes, 5);
    assert!(
        rep.folders_to_create
            .contains(&local_root.join("sub").display().to_string()),
        "{:?}",
        rep.folders_to_create
    );
    assert!(!local_root.join("sub").exists(), "must not create subdirs");
    assert!(
        !rep.items
            .iter()
            .any(|i| i.source == "/Media/sub/nested/too_deep.jpg"),
        "depth=1 must not include depth=2 children"
    );
    assert!(
        rep.items
            .iter()
            .any(|i| i.source == "/Media/done.jpg" && i.action == DryRunAction::Skip)
    );
    cleanup(&paths);
}

#[tokio::test]
async fn plan_get_share_walks_tree_without_download_or_save() {
    use super::dry_run::DryRunAction;
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/shorturlinfo"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "errno": 0, "title": "pack", "fcount": 2
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/share/list"))
        .and(query_param("root", "1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "errno": 0,
            "list": [
                {"fs_id": 1, "server_filename": "done.bin", "path": "/done.bin", "size": 10, "isdir": 0},
                {"fs_id": 2, "server_filename": "docs", "path": "/docs", "size": 0, "isdir": 1},
            ]
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/share/list"))
        .and(query_param("dir", "/docs"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "errno": 0,
            "list": [
                {"fs_id": 3, "server_filename": "readme.txt", "path": "/docs/readme.txt", "size": 25, "isdir": 0},
            ]
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/share/download"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/share/transfer"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&server)
        .await;

    let paths = sandbox("dry-get-share");
    let ops = mocked_ops(&server, &paths).await;
    let dest = paths.state_dir.join("share-out");
    std::fs::create_dir_all(&dest).unwrap();
    std::fs::write(dest.join("done.bin"), b"0123456789").unwrap();

    let rep = ops
        .plan_get(
            None,
            "https://www.terabox.com/s/1AbCdEf",
            None,
            &Fetch {
                to: Some(dest.clone()),
                recursive: true,
                ..Default::default()
            },
            &tokio_util::sync::CancellationToken::new(),
        )
        .await
        .expect("plan share");

    assert_eq!(rep.kind, Kind::Folder);
    assert_eq!(rep.transfer_files, 1);
    assert_eq!(rep.transfer_bytes, 25);
    assert_eq!(rep.skipped_files, 1);
    assert_eq!(rep.skipped_bytes, 10);
    assert_eq!(
        rep.folders_to_create,
        vec![dest.join("docs").display().to_string()]
    );
    assert!(!dest.join("docs").exists(), "must not create share subdirs");
    assert!(
        rep.items
            .iter()
            .any(|i| i.source == "/docs/readme.txt" && i.action == DryRunAction::Transfer)
    );
    cleanup(&paths);
}

#[tokio::test]
async fn plan_put_classifies_files_and_folders_without_mutating_drive() {
    use super::dry_run::{DryRunAction, DryRunDirection};

    let paths = sandbox("dry-put");
    let server = wiremock::MockServer::start().await;
    let drive = mount_drive(&server).await;
    drive.dir("/docs");
    drive.dir("/docs/in");
    drive.file("/docs/in/same.txt", 5);
    drive.file("/docs/in/diff.txt", 99);

    let ops = mocked_ops(&server, &paths).await;
    let root = local_tree(
        "dry-put-tree",
        &[
            ("in/same.txt", b"hello".as_slice()),
            ("in/diff.txt", b"new".as_slice()),
            ("in/sub/fresh.txt", b"world!".as_slice()),
        ],
    );

    let cancel = tokio_util::sync::CancellationToken::new();
    let rep = ops
        .plan_put(
            None,
            &[root.join("in")],
            &Put {
                to: Some("/docs".to_string()),
                recursive: true,
                ..Default::default()
            },
            &cancel,
        )
        .await
        .expect("plan put");

    assert_eq!(rep.direction, DryRunDirection::Upload);
    assert_eq!(rep.kind, Kind::Folder);
    assert_eq!(rep.transfer_files, 1);
    assert_eq!(rep.transfer_bytes, 6);
    assert_eq!(rep.skipped_files, 1);
    assert_eq!(rep.skipped_bytes, 5);
    assert_eq!(rep.collisions, 1);
    assert_eq!(rep.folders_to_create, vec!["/docs/in/sub".to_string()]);
    assert!(
        rep.items
            .iter()
            .any(|i| i.target == "/docs/in/same.txt" && i.action == DryRunAction::Skip)
    );
    assert!(
        rep.items
            .iter()
            .any(|i| i.target == "/docs/in/diff.txt" && i.action == DryRunAction::Collision)
    );
    assert!(
        rep.items
            .iter()
            .any(|i| i.target == "/docs/in/sub/fresh.txt" && i.action == DryRunAction::Transfer)
    );

    // With force = true, existing diff.txt and same.txt become Overwrite.
    let rep_force = ops
        .plan_put(
            None,
            &[root.join("in")],
            &Put {
                to: Some("/docs".to_string()),
                recursive: true,
                force: true,
                ..Default::default()
            },
            &cancel,
        )
        .await
        .expect("plan put force");
    assert_eq!(rep_force.collisions, 0);
    assert_eq!(rep_force.skipped_files, 0);
    assert_eq!(rep_force.transfer_files, 3);
    assert_eq!(rep_force.transfer_bytes, 14);
    assert_eq!(
        rep_force
            .items
            .iter()
            .filter(|i| i.action == DryRunAction::Overwrite)
            .count(),
        2
    );

    let seen = server.received_requests().await.expect("requests");
    assert!(
        seen.iter().all(|r| !matches!(
            r.url.path(),
            "/api/create"
                | "/api/precreate"
                | "/rest/2.0/pcs/file"
                | "/rest/2.0/pcs/superfile2"
                | "/api/upload"
        )),
        "plan_put must make zero mutating or upload requests: {seen:?}"
    );
    let _ = std::fs::remove_dir_all(&root);
    cleanup(&paths);
}

#[tokio::test]
async fn trash_list_paginates_despite_zero_total_and_stops_on_short_or_stuck_page() {
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let page1_items: Vec<serde_json::Value> = (1..=100u64)
        .map(|i| {
            serde_json::json!({
                "fs_id": i,
                "server_filename": format!("file_{i}.bin"),
                "path": format!("/dir/file_{i}.bin"),
                "isdir": 0,
                "size": i * 10,
                "leftTime": 29,
                "server_mtime": 1_700_000_000 + i,
            })
        })
        .collect();
    let page2_items = vec![
        serde_json::json!({
            "fs_id": 101,
            "server_filename": "old_dir",
            "path": "/old_dir",
            "isdir": 1,
            "leftTime": 5,
            "server_mtime": 1_700_000_200u64,
        }),
        serde_json::json!({
            "fs_id": 102,
            "server_filename": "note.txt",
            "path": "/sub/note.txt",
            "isdir": 0,
            "size": 4096,
            "md5": "abc123",
            "leftTime": 26,
            "server_mtime": 1_700_000_300u64,
            "thumbs": {"url1": "https://t/1", "url3": "https://t/3"},
        }),
    ];

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/recycle/list"))
        .and(query_param("page", "1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "errno": 0,
            "total": 0,
            "list": page1_items,
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/recycle/list"))
        .and(query_param("page", "2"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "errno": 0,
            "total": 0,
            "list": page2_items,
        })))
        .mount(&server)
        .await;

    let paths = sandbox("trash-list-page");
    let ops = mocked_ops(&server, &paths).await;
    let listed = ops.trash_list(None, 500).await.expect("trash list");
    assert_eq!(listed.len(), 102);
    assert_eq!(listed[0].fs_id, 1);
    assert!(!listed[0].is_dir);
    assert!(listed[100].is_dir);
    assert_eq!(listed[100].left_days, Some(5));
    assert_eq!(listed[101].size, 4096);
    assert_eq!(listed[101].md5.as_deref(), Some("abc123"));
    assert_eq!(listed[101].thumb.as_deref(), Some("https://t/1"));
    assert_eq!(listed[101].preview.as_deref(), Some("https://t/3"));
    cleanup(&paths);

    // Stuck-page guard: if page 2 repeats the same leading fs_id as page 1, terminate cleanly.
    let stuck_server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/recycle/list"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "errno": 0,
            "total": 0,
            "list": (1..=100u64).map(|i| serde_json::json!({
                "fs_id": i,
                "server_filename": format!("f_{i}"),
                "path": format!("/f_{i}"),
                "isdir": 0,
                "size": 1,
            })).collect::<Vec<_>>(),
        })))
        .expect(2)
        .mount(&stuck_server)
        .await;
    let paths2 = sandbox("trash-list-stuck");
    let ops2 = mocked_ops(&stuck_server, &paths2).await;
    let stuck = ops2.trash_list(None, 500).await.expect("stuck stops");
    assert_eq!(stuck.len(), 100);
    cleanup(&paths2);
}

#[tokio::test]
async fn trash_restore_delete_clear_wire_shapes_and_cache_invalidation() {
    use wiremock::matchers::{body_string_contains, method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/list"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "errno": 0,
            "list": []
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/recycle/restore"))
        .and(query_param("bdstoken", ""))
        .and(query_param("async", "1"))
        .and(body_string_contains("fidlist=%5B11%2C22%5D"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "errno": 0,
            "taskid": 777
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/recycle/delete"))
        .and(query_param("bdstoken", ""))
        .and(body_string_contains("fidlist=%5B33%5D"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "errno": 0,
            "taskid": 888
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/recycle/clear"))
        .and(query_param("bdstoken", ""))
        .and(query_param("async", "1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "errno": 0,
            "taskid": 999
        })))
        .mount(&server)
        .await;

    let paths = sandbox("trash-writes");
    let ops = mocked_ops(&server, &paths).await;
    // Empty input refused client-side before any HTTP request.
    assert!(ops.trash_restore(None, &[]).await.is_err());
    assert!(ops.trash_delete(None, &[]).await.is_err());

    // Populate listing cache and confirm trash_restore invalidates it.
    let _ = ops.list(None, "/sub", 100).await.expect("seed list");
    assert!(ops.cached_listing(None, "/sub").unwrap().is_some());

    let restored = ops
        .trash_restore(None, &[11, 22, 11])
        .await
        .expect("restore");
    assert_eq!(restored.restored, vec![11, 22]);
    assert_eq!(restored.task_id, Some(777));
    assert!(
        ops.cached_listing(None, "/sub").unwrap().is_none(),
        "trash_restore must clear cached listings for active profile"
    );

    let deleted = ops.trash_delete(None, &[33]).await.expect("delete");
    assert_eq!(deleted.deleted, vec![33]);
    assert_eq!(deleted.task_id, Some(888));

    let cleared = ops.trash_clear(None).await.expect("clear");
    assert_eq!(cleared.task_id, Some(999));
    cleanup(&paths);

    // `-6` on recycle endpoints maps to AuthExpired.
    let expired_server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/recycle/list"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "errno": -6
        })))
        .mount(&expired_server)
        .await;
    let paths2 = sandbox("trash-auth-expired");
    let ops2 = mocked_ops(&expired_server, &paths2).await;
    let err = ops2.trash_list(None, 10).await.unwrap_err();
    assert!(matches!(err, TeraBoxError::AuthExpired), "got {err:?}");
    cleanup(&paths2);
}

#[tokio::test]
async fn share_list_and_cancel_parse_nested_data_and_revoke() {
    use wiremock::matchers::{body_string_contains, method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let page1_shares: Vec<serde_json::Value> = (1..=100u64)
        .map(|i| {
            serde_json::json!({
                "share_id": i,
                "name": format!("share_{i}"),
                "surl": format!("https://1024terabox.com/s/1code{i}"),
                "passwd": "",
                "ctime": 1_700_000_000u64,
                "expired_day": 0,
                "expired_type": -1,
                "file_cnt": 1,
                "size": 1024,
                "status": 0,
                "is_pay_link": false,
            })
        })
        .collect();
    let page2_shares = vec![
        serde_json::json!({
            "share_id": 101,
            "name": "protected_pack",
            "surl": "https://1024terabox.com/s/1test101",
            "passwd": "ab12",
            "ctime": 1_700_000_000u64,
            "expired_day": 7,
            "expired_type": 1,
            "file_cnt": 3,
            "size": 2048,
            "status": 0,
            "is_pay_link": false,
        }),
        serde_json::json!({
            "share_id": 102,
            "name": "old_cancelled",
            "surl": "1short102",
            "passwd": "",
            "ctime": 1_690_000_000u64,
            "expired_day": 0,
            "expired_type": -1,
            "file_cnt": 1,
            "size": 512,
            "status": 10,
            "is_pay_link": true,
        }),
    ];

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/share/teratransfer/sharelist"))
        .and(query_param("page", "1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "errno": 0,
            "data": {
                "Page": 1,
                "Total": 102,
                "share_list": page1_shares,
            }
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/share/teratransfer/sharelist"))
        .and(query_param("page", "2"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "errno": 0,
            "data": {
                "Page": 2,
                "Total": 102,
                "share_list": page2_shares,
            }
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/share/cancel"))
        .and(query_param("bdstoken", ""))
        .and(body_string_contains("shareid_list=%5B501%2C502%5D"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "errno": 0
        })))
        .mount(&server)
        .await;

    let paths = sandbox("share-manage");
    let ops = mocked_ops(&server, &paths).await;
    assert!(ops.share_cancel(None, &[]).await.is_err());

    let rep = ops.share_list(None, 200).await.expect("share list");
    assert_eq!(rep.total, 102);
    assert_eq!(rep.shares.len(), 102);
    assert_eq!(rep.shares[0].password, None);
    assert!(rep.shares[0].active);
    assert_eq!(rep.shares[100].link, "https://1024terabox.com/s/1test101");
    assert_eq!(rep.shares[100].password.as_deref(), Some("ab12"));
    assert_eq!(rep.shares[100].expires_at, Some(1_700_000_000 + 7 * 86_400));
    assert_eq!(rep.shares[101].link, "https://www.terabox.com/s/1short102");
    assert!(!rep.shares[101].active);
    assert!(rep.shares[101].is_pay_link);
    assert_eq!(rep.shares[101].expired_type, -1);

    let cancel = ops
        .share_cancel(None, &[501, 502, 501])
        .await
        .expect("share cancel");
    assert_eq!(cancel.cancelled, vec![501, 502]);
    cleanup(&paths);
}

#[tokio::test]
async fn default_concurrency_reflects_membership_tier() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let vip_server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/rest/2.0/membership/proxy/user"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "error_code": 0,
            "data": {"member_info": {"is_vip": 1, "vip_level": 2}}
        })))
        .expect(1)
        .mount(&vip_server)
        .await;
    let p_vip = sandbox("conc-vip");
    let ops_vip = mocked_ops(&vip_server, &p_vip).await;
    assert_eq!(
        ops_vip.default_concurrency(None).await,
        super::PREMIUM_CONCURRENCY
    );
    // Second call uses the cached vip flag without a second HTTP ask.
    assert_eq!(
        ops_vip.default_concurrency(None).await,
        super::PREMIUM_CONCURRENCY
    );
    cleanup(&p_vip);

    let free_server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/rest/2.0/membership/proxy/user"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "error_code": 0,
            "data": {"member_info": {"is_vip": 0}}
        })))
        .mount(&free_server)
        .await;
    let p_free = sandbox("conc-free");
    let ops_free = mocked_ops(&free_server, &p_free).await;
    assert_eq!(
        ops_free.default_concurrency(None).await,
        super::DEFAULT_CONCURRENCY
    );
    cleanup(&p_free);

    let err_server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/rest/2.0/membership/proxy/user"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&err_server)
        .await;
    let p_err = sandbox("conc-err");
    let ops_err = mocked_ops(&err_server, &p_err).await;
    assert_eq!(
        ops_err.default_concurrency(None).await,
        super::DEFAULT_CONCURRENCY
    );
    cleanup(&p_err);
}

#[tokio::test]
async fn transfer_pool_shares_slot_budget_and_recovers_cancelled_waiters() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio_util::sync::CancellationToken;

    let pool = Arc::new(super::TransferPool::new());
    let cancel = CancellationToken::new();

    // Two active operations each asking for concurrency 2 share a global limit of 2 slots.
    let _g1 = pool.register_op(2);
    let _g2 = pool.register_op(2);

    let active = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    let mut handles = Vec::new();
    for _ in 0..6 {
        let pool = Arc::clone(&pool);
        let cancel = cancel.clone();
        let active = Arc::clone(&active);
        let peak = Arc::clone(&peak);
        handles.push(tokio::spawn(async move {
            let _permit = pool.acquire(&cancel).await.expect("permit");
            let cur = active.fetch_add(1, Ordering::SeqCst) + 1;
            peak.fetch_max(cur, Ordering::SeqCst);
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            active.fetch_sub(1, Ordering::SeqCst);
        }));
    }
    for h in handles {
        h.await.expect("task");
    }
    assert!(
        peak.load(Ordering::SeqCst) <= 2,
        "peak concurrent slots exceeded shared limit: {}",
        peak.load(Ordering::SeqCst)
    );
    assert_eq!(pool.in_flight(), 0);

    // Cancelling a queued waiter leaks zero permits.
    let held1 = pool.acquire(&cancel).await.expect("held1");
    let held2 = pool.acquire(&cancel).await.expect("held2");
    assert_eq!(pool.in_flight(), 2);

    let waiter_cancel = CancellationToken::new();
    let pool_wait = Arc::clone(&pool);
    let wc = waiter_cancel.clone();
    let waiter = tokio::spawn(async move { pool_wait.acquire(&wc).await.is_err() });
    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    waiter_cancel.cancel();
    assert!(waiter.await.expect("waiter"), "cancelled waiter errors");

    drop(held1);
    drop(held2);
    assert_eq!(pool.in_flight(), 0, "no permit leaked across cancellation");
}

#[tokio::test]
async fn list_uncached_reads_entries_without_populating_listing_cache() {
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/list"))
        .and(query_param("dir", "/Sub"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "errno": 0,
            "list": [
                {"server_filename": "a.jpg", "path": "/Sub/a.jpg", "isdir": 0, "size": 42}
            ]
        })))
        .mount(&server)
        .await;

    let paths = sandbox("list-uncached");
    let ops = mocked_ops(&server, &paths).await;
    let rows = ops
        .list_uncached(None, "/Sub", 1000)
        .await
        .expect("list_uncached");
    assert_eq!(rows.len(), 1);
    assert!(
        ops.cached_listing(None, "/Sub")
            .expect("cache read")
            .is_none(),
        "list_uncached must not populate ListingCache"
    );
    cleanup(&paths);
}

#[tokio::test]
async fn get_invoker_redeems_ticket_decrypts_share_items_and_walks_subfolders() {
    use wiremock::matchers::{header, method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    let dlink_root = format!("{}/cdn/root.bin", server.uri());
    let dlink_sub = format!("{}/cdn/sub.txt", server.uri());

    let share_items_json = serde_json::json!([
        {
            "isdir": 0,
            "path": "/root.bin",
            "fs_id": 101,
            "size": 5,
            "isenum": 0,
            "resource_type": 0,
            "dlink": dlink_root,
            "context": ""
        },
        {
            "isdir": 1,
            "path": "/folder",
            "fs_id": 102,
            "size": 0,
            "isenum": 1,
            "resource_type": 0,
            "dlink": "",
            "context": "ctx_folder_102"
        }
    ])
    .to_string();
    let encrypted_items = crate::wire::crypto::encrypt_invoker_share_items(&share_items_json);
    let info_json = serde_json::json!({
        "download_share_items": encrypted_items
    })
    .to_string();

    Mock::given(method("GET"))
        .and(path("/api/invoker/ack"))
        .and(query_param(
            "browserid",
            "cOcZFaNlbSnNWjqRLIgZHnVsTzjtHLwwC5qq4Y7MdgHLhn4NL4WZiXQ4-kg=",
        ))
        .and(query_param("seq", "98765"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "errno": 0,
            "info": info_json
        })))
        .expect(1)
        .mount(&server)
        .await;

    Mock::given(method("POST"))
        .and(path("/api/sharedownload"))
        .and(query_param("start", "0"))
        .and(query_param("limit", "200"))
        .and(header("Content-Type", "application/x-www-form-urlencoded"))
        .and(header("X-Download-From", "baiduyun"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "errno": 0,
            "list": [
                {
                    "isdir": 0,
                    "path": "/folder/sub.txt",
                    "fs_id": 103,
                    "size": 6,
                    "isenum": 0,
                    "resource_type": 0,
                    "dlink": dlink_sub,
                    "context": ""
                }
            ]
        })))
        .expect(1)
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/cdn/root.bin"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(b"hello".to_vec()))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/cdn/sub.txt"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(b"nested".to_vec()))
        .expect(1)
        .mount(&server)
        .await;

    let paths = sandbox("invoker-share");
    let ops = mocked_ops(&server, &paths).await;
    let out_dir = paths.state_dir.join("out");
    let fetch = Fetch {
        to: Some(out_dir.clone()),
        recursive: true,
        ..Default::default()
    };
    let report = ops
        .get_invoker_with_progress(
            None,
            "cOcZFaNlbSnNWjqRLIgZHnVsTzjtHLwwC5qq4Y7MdgHLhn4NL4WZiXQ4-kg=",
            "98765",
            &fetch,
            &crate::progress::silent(),
            &tokio_util::sync::CancellationToken::new(),
        )
        .await
        .expect("get_invoker_with_progress");

    assert!(report.complete(), "failures: {:?}", report.failures);
    assert_eq!(report.files.len(), 2);
    assert_eq!(
        std::fs::read(out_dir.join("root.bin")).expect("root.bin"),
        b"hello"
    );
    assert_eq!(
        std::fs::read(out_dir.join("folder").join("sub.txt")).expect("sub.txt"),
        b"nested"
    );
    cleanup(&paths);
}

#[tokio::test]
async fn copy_into_existing_folder_carries_dest_and_basename() {
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    mount_present(&server, "/docs/a.md", 0).await;
    mount_present(&server, "/docs/b.md", 0).await;
    mount_present(&server, "/archive", 1).await;
    mount_absent(&server, "/archive/a.md").await;
    mount_absent(&server, "/archive/b.md").await;
    Mock::given(method("POST"))
        .and(path("/api/filemanager"))
        .and(query_param("opera", "copy"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"errno": 0, "taskid": 11})),
        )
        .expect(1)
        .mount(&server)
        .await;
    let paths = sandbox("copy-folder-ok");
    let ops = mocked_ops(&server, &paths).await;

    let report = ops
        .copy(
            None,
            &["docs/a.md".to_string(), "docs/b.md".to_string()],
            "archive",
        )
        .await
        .expect("copy");
    assert_eq!(report.copied.len(), 2);
    assert_eq!(report.copied[0].from, "/docs/a.md");
    assert_eq!(report.copied[0].to, "/archive/a.md");
    assert_eq!(report.copied[1].from, "/docs/b.md");
    assert_eq!(report.copied[1].to, "/archive/b.md");
    assert_eq!(
        serde_json::to_value(&report).expect("json"),
        serde_json::json!({
            "copied": [
                {"from": "/docs/a.md", "to": "/archive/a.md"},
                {"from": "/docs/b.md", "to": "/archive/b.md"},
            ]
        })
    );

    let request = the_request(&server, "/api/filemanager")
        .await
        .expect("one call");
    assert!(
        request
            .url
            .query_pairs()
            .any(|(k, v)| k == "opera" && v == "copy")
    );
    assert!(
        request
            .url
            .query_pairs()
            .any(|(k, v)| k == "onnest" && v == "fail")
    );
    assert!(
        request
            .url
            .query_pairs()
            .any(|(k, v)| k == "devuid" && v == "WORK-DEVICE")
    );
    let fields = form_fields(&request.body);
    let filelist: serde_json::Value =
        serde_json::from_str(fields.get("filelist").expect("filelist")).expect("json");
    assert_eq!(
        filelist,
        serde_json::json!([
            {"path": "/docs/a.md", "dest": "/archive", "newname": "a.md"},
            {"path": "/docs/b.md", "dest": "/archive", "newname": "b.md"},
        ])
    );
    assert_eq!(fields.get("async").map(String::as_str), Some("2"));
    cleanup(&paths);
}

#[tokio::test]
async fn copy_single_source_to_new_path_renames_under_existing_parent() {
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    mount_present(&server, "/docs/a.md", 0).await;
    mount_absent(&server, "/docs/a-copy.md").await;
    mount_present(&server, "/docs", 1).await;
    Mock::given(method("POST"))
        .and(path("/api/filemanager"))
        .and(query_param("opera", "copy"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"errno": 0, "taskid": 12})),
        )
        .expect(1)
        .mount(&server)
        .await;
    let paths = sandbox("copy-rename-ok");
    let ops = mocked_ops(&server, &paths).await;

    let report = ops
        .copy(None, &["docs/a.md".to_string()], "docs/a-copy.md")
        .await
        .expect("copy rename");
    assert_eq!(report.copied.len(), 1);
    assert_eq!(report.copied[0].from, "/docs/a.md");
    assert_eq!(report.copied[0].to, "/docs/a-copy.md");

    let request = the_request(&server, "/api/filemanager")
        .await
        .expect("one call");
    let fields = form_fields(&request.body);
    let filelist: serde_json::Value =
        serde_json::from_str(fields.get("filelist").expect("filelist")).expect("json");
    assert_eq!(
        filelist,
        serde_json::json!([
            {"path": "/docs/a.md", "dest": "/docs", "newname": "a-copy.md"},
        ])
    );
    cleanup(&paths);
}

#[tokio::test]
async fn copy_refuses_root_missing_collisions_and_self_nesting_before_calling_filemanager() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    mount_present(&server, "/a/x.txt", 0).await;
    mount_present(&server, "/b/x.txt", 0).await;
    mount_present(&server, "/dir", 1).await;
    mount_present(&server, "/dir/sub", 1).await;
    mount_present(&server, "/dest", 1).await;
    mount_present(&server, "/dest/taken.txt", 0).await;
    mount_absent(&server, "/gone.txt").await;
    mount_absent(&server, "/dest/x.txt").await;
    mount_absent(&server, "/dir/dir").await;
    mount_absent(&server, "/dir/sub/dir").await;
    Mock::given(method("POST"))
        .and(path("/api/filemanager"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&server)
        .await;
    let paths = sandbox("copy-guards");
    let ops = mocked_ops(&server, &paths).await;

    assert_eq!(
        ops.copy(None, &["/".to_string()], "/dest")
            .await
            .unwrap_err()
            .kind(),
        "DriveRoot"
    );
    assert_eq!(
        ops.copy(None, &[], "/dest").await.unwrap_err().kind(),
        "Internal"
    );
    assert_eq!(
        ops.copy(None, &["/gone.txt".to_string()], "/dest")
            .await
            .unwrap_err()
            .kind(),
        "NoSuchPath"
    );
    assert_eq!(
        ops.copy(None, &["/a/x.txt".to_string()], "/dest/taken.txt")
            .await
            .unwrap_err()
            .kind(),
        "TargetExists"
    );
    assert_eq!(
        ops.copy(
            None,
            &["/a/x.txt".to_string(), "/b/x.txt".to_string()],
            "/dest"
        )
        .await
        .unwrap_err()
        .kind(),
        "TargetExists"
    );
    assert_eq!(
        ops.copy(
            None,
            &["/a/x.txt".to_string(), "/b/x.txt".to_string()],
            "/dest/taken.txt"
        )
        .await
        .unwrap_err()
        .kind(),
        "Internal"
    );
    assert_eq!(
        ops.copy(None, &["/dir".to_string()], "/dir")
            .await
            .unwrap_err()
            .kind(),
        "Internal"
    );
    assert_eq!(
        ops.copy(None, &["/dir".to_string()], "/dir/sub")
            .await
            .unwrap_err()
            .kind(),
        "Internal"
    );
    cleanup(&paths);
}
