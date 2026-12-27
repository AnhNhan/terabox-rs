//! Auth-gate test. The login contract tests were removed with the endpoint rewrite: they asserted
//! against `/passport/*` shapes I had invented, which the live server proved wrong. They come back
//! as replay of a real `--wire-dump` transcript, not as more hand-built shapes.

use terabox_core::config::Paths;
use terabox_core::ops::Ops;

fn paths(tag: &str) -> Paths {
    static INIT: std::sync::Once = std::sync::Once::new();
    INIT.call_once(|| unsafe { std::env::set_var("TERABOX_NO_KEYRING", "1") });
    let root = std::env::temp_dir().join(format!("terabox-test-{tag}-{}", std::process::id()));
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

#[tokio::test]
async fn listing_without_a_session_fails_before_any_request() {
    let ops = Ops::new(paths("gated"), None).await.expect("ops");
    let error = ops.list(None, "/", 10).await.unwrap_err();
    assert_eq!(error.kind(), "AuthRequired");
}
