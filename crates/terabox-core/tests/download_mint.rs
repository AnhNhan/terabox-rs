//! Live reference comparison of the two drive dlink mints for one file: the active
//! `api/filemetas` mint and the standalone reference signer
//! (`api/home/info` → RC4 → `api/download`, `wire::crypto::home_info_sign`).
//!
//! `ops` uses `api/filemetas` exclusively; this ignored test verifies that the standalone
//! `home_info_sign` reference continues to match the production server if ever needed. It is ignored by
//! default because it needs a real session and spends two asks.
//!
//! ```text
//! TERABOX_NDUS=… TERABOX_FSID=… TERABOX_PATH=/dir/file.bin \
//!   cargo test --test download_mint -- --ignored --nocapture
//! ```
//!
//! `uk` is not needed as input: `api/home/info` hands the client the one it wants, which is what
//! the signed ask carries.

use std::collections::BTreeMap;

use terabox_core::wire::WireClient;
use terabox_core::wire::crypto::home_info_sign;
use terabox_core::wire::endpoints::Endpoints;
use url::Url;

fn env(name: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| panic!("set {name} (see the module comment)"))
}

/// The digest the live server accepts, and the link it buys.
#[tokio::test]
#[ignore = "hits the live terabox.com home/info + download endpoints"]
async fn live_home_info_digest_mints_a_real_dlink() {
    let endpoints = Endpoints::default(); // https://www.terabox.com
    let wire = WireClient::new(endpoints.clone(), None)
        .await
        .expect("wire client");
    wire.replace_cookies(&BTreeMap::from([("ndus".to_string(), env("TERABOX_NDUS"))]));

    // 1. The handout. `sign2` arrives as JavaScript source; nothing here runs it — only its shape
    //    is checked, so a server that swapped cipher shows up as a failure rather than a surprise.
    let handout = wire
        .get_json(endpoints.home_info(), &endpoints.web_query())
        .await
        .expect("home/info");
    let data = handout.get("data").cloned().unwrap_or(handout.clone());
    let sign1 = data["sign1"].as_str().expect("sign1").to_string();
    let sign3 = data["sign3"].as_str().expect("sign3").to_string();
    let sign2 = data["sign2"].as_str().expect("sign2").to_string();
    let uk = match data.get("uk") {
        Some(serde_json::Value::String(text)) => text.clone(),
        Some(value) => value.to_string(),
        None => String::new(),
    };
    let timestamp = data["timestamp"].as_u64().expect("timestamp").to_string();
    // The two marks of the RC4 the app ships: byte indexing and the 256-state modulus. If the
    // server swaps the construction, this fails instead of quietly minting refused digests.
    assert!(
        sign2.contains("charCodeAt") && sign2.contains("%256"),
        "sign2 no longer looks like RC4: {sign2}"
    );

    // 2. The digest, from the port.
    let sign = home_info_sign(&sign1, &sign3);
    assert_eq!(sign.len(), 56, "40 keystream bytes base64 to 56 characters");

    // 3. The signed mint.
    let fs_id = env("TERABOX_FSID");
    let mut query = endpoints.web_query();
    query.push(("uk", uk.clone()));
    query.push(("fidlist", format!("[{fs_id}]")));
    query.push(("type", "dlink".to_string()));
    query.push(("primaryid", fs_id.clone()));
    query.push(("vip", "0".to_string()));
    query.push(("need_speed", "0".to_string()));
    query.push(("sign", sign.clone()));
    query.push(("timestamp", timestamp.clone()));
    let answered = wire
        .get_json(endpoints.download(), &query)
        .await
        .expect("api/download");
    assert_eq!(
        answered["errno"].as_i64(),
        Some(0),
        "the reference digest was refused: {answered}"
    );
    let signed = answered["dlink"][0]["dlink"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    assert!(!signed.is_empty(), "errno 0 with no link: {answered}");

    // 4. The same file through the primary mint, for the comparison the fallback is judged against.
    let mut primary = endpoints.web_query();
    primary.push(("target", format!("[\"{}\"]", env("TERABOX_PATH"))));
    primary.push(("dlink", "1".to_string()));
    primary.push(("origin", "dlna".to_string()));
    let prefix = |url: &str| -> String {
        Url::parse(url)
            .ok()
            .and_then(|u| {
                u.query_pairs()
                    .find(|(k, _)| k == "sign")
                    .map(|(_, v)| v.chars().take(10).collect::<String>())
            })
            .unwrap_or_default()
    };

    println!("uk={uk} fs_id={fs_id} timestamp={timestamp}");
    let expires = Url::parse(&signed)
        .ok()
        .and_then(|u| {
            u.query_pairs()
                .find(|(k, _)| k == "expires")
                .map(|(_, v)| v.into_owned())
        })
        .unwrap_or_default();
    println!("signed dlink: sign={} expires={}", prefix(&signed), expires);
    println!(
        "primary answer: {}",
        wire.get_json(endpoints.filemetas(), &primary)
            .await
            .map(|v| {
                let link = v["info"][0]["dlink"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string();
                format!(
                    "errno={} sign={} size={}",
                    v["errno"],
                    prefix(&link),
                    v["info"][0]["size"]
                )
            })
            .unwrap_or_else(|e| format!("errored: {e}"))
    );
}
