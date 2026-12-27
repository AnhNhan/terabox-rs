//! The anti-bot challenge loop against a mocked server: the deltas that go out are the ones the
//! solver derived, the ticket that comes back lands in the jar, a wrong answer buys a fresh
//! challenge rather than an error, and the rate limit names its wait.
//!
//! The geometry is the unit tests' synthetic board (gap at (70,30), tile start (8,50), so the
//! wire must carry `delta_x=62&delta_y=-20`) scaled through the same data-URL response shape the
//! live server answers with.

use terabox_core::captcha;
use terabox_core::wire::WireClient;
use terabox_core::wire::endpoints::Endpoints;
use url::Url;
use wiremock::matchers::{body_string_contains, method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn speckle(x: u32, y: u32, channel: u32) -> u8 {
    let h = x.wrapping_mul(73856093) ^ y.wrapping_mul(19349663) ^ channel.wrapping_mul(83492791);
    (h % 251) as u8
}

/// The getslide response for a board whose gap the solver must find at (70,30).
fn challenge_json() -> serde_json::Value {
    const MW: u32 = 120;
    const MH: u32 = 80;
    const T: u32 = 24;
    const GX: u32 = 70;
    const GY: u32 = 30;
    let mut master = image::RgbImage::new(MW, MH);
    for y in 0..MH {
        for x in 0..MW {
            let in_gap = (GX..GX + T).contains(&x) && (GY..GY + T).contains(&y);
            let on_border = in_gap && (x == GX || y == GY || x == GX + T - 1 || y == GY + T - 1);
            let pixel = if on_border {
                image::Rgb([235, 235, 235])
            } else if in_gap {
                image::Rgb([
                    (speckle(x, y, 0) as u16 * 55 / 100) as u8,
                    (speckle(x, y, 1) as u16 * 55 / 100) as u8,
                    (speckle(x, y, 2) as u16 * 55 / 100) as u8,
                ])
            } else {
                image::Rgb([speckle(x, y, 0), speckle(x, y, 1), speckle(x, y, 2)])
            };
            master.put_pixel(x, y, pixel);
        }
    }
    let mut piece = image::RgbaImage::new(T, T);
    for y in 0..T {
        for x in 0..T {
            piece.put_pixel(
                x,
                y,
                image::Rgba([
                    speckle(GX + x, GY + y, 0),
                    speckle(GX + x, GY + y, 1),
                    speckle(GX + x, GY + y, 2),
                    255,
                ]),
            );
        }
    }
    let url = |image: &image::DynamicImage| {
        let mut bytes = Vec::new();
        image
            .write_to(
                &mut std::io::Cursor::new(&mut bytes),
                image::ImageFormat::Png,
            )
            .expect("encode");
        format!(
            "data:image/png;base64,{}",
            base64::Engine::encode(&base64::engine::general_purpose::STANDARD, bytes)
        )
    };
    serde_json::json!({
        "errno": 0,
        "data": {
            "challenge_id": "wiremock-challenge",
            "master_image": url(&image::DynamicImage::ImageRgb8(master)),
            "master_width": MW, "master_height": MH,
            "tile_image": url(&image::DynamicImage::ImageRgba8(piece)),
            "tile_width": T, "tile_height": T,
            "tile_x": 8, "tile_y": 50,
            "relation_logid": "",
        }
    })
}

fn ticket_json(token: &str) -> serde_json::Value {
    serde_json::json!({
        "errno": 0,
        "data": { "capt_token": token, "expire": 1_893_456_000_i64, "relation_logid": "" }
    })
}

async fn wire(server: &MockServer) -> WireClient {
    let endpoints = Endpoints {
        host: Url::parse(&server.uri()).expect("mock uri"),
    };
    WireClient::new(endpoints, None).await.expect("wire client")
}

/// The getslide stub as a builder-less pair, because wiremock's `.and()` lives on the matcher
/// chain before `respond_with`: tests that add matchers spell the chain out.
fn getslide_mock() -> Mock {
    getslide_matching().respond_with(challenge_response())
}

fn getslide_matching() -> wiremock::MockBuilder {
    Mock::given(method("GET")).and(path("/captcha/getslide"))
}

fn challenge_response() -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(challenge_json())
}

#[tokio::test]
async fn unlock_sends_the_solved_deltas_and_banks_the_ticket() {
    let server = MockServer::start().await;
    getslide_matching()
        .and(query_param("relation_logid", "386658022420003807"))
        .respond_with(challenge_response())
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/captcha/checkslide"))
        .and(body_string_contains("challenge_id=wiremock-challenge"))
        .and(body_string_contains("delta_x=62"))
        .and(body_string_contains("delta_y=-20"))
        .and(body_string_contains("relation_logid=386658022420003807"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(ticket_json("ticket-token"))
                // The live server also sets the cookie; the jar must end up with the ticket
                // either way, which is what the assertion below the call checks.
                .insert_header("set-cookie", "captcha_ticket=ticket-token; Path=/"),
        )
        .expect(1)
        .mount(&server)
        .await;

    let wire = wire(&server).await;
    let ticket = captcha::unlock(&wire, Some("386658022420003807"))
        .await
        .expect("unlock");
    assert_eq!(ticket.token, "ticket-token");
    assert_eq!(ticket.expires_at, 1_893_456_000);
    // Seeded explicitly, not only absorbed from Set-Cookie: regional hosts outside terabox.com
    // are not covered by the cookie's Domain attribute, and the jar is name-keyed.
    assert_eq!(
        wire.cookie("captcha_ticket").as_deref(),
        Some("ticket-token")
    );
}

#[tokio::test]
async fn a_wrong_answer_fetches_a_fresh_challenge_and_retries() {
    let server = MockServer::start().await;
    getslide_mock().expect(2).mount(&server).await;
    // First answer refused (errno 2 consumes the challenge), second accepted.
    Mock::given(method("POST"))
        .and(path("/captcha/checkslide"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "errno": 2, "show_msg": "check captcha fail"
        })))
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/captcha/checkslide"))
        .respond_with(ResponseTemplate::new(200).set_body_json(ticket_json("second-try")))
        .with_priority(2)
        .mount(&server)
        .await;

    let wire = wire(&server).await;
    let ticket = captcha::unlock(&wire, None).await.expect("unlock");
    assert_eq!(ticket.token, "second-try");
}

#[tokio::test]
async fn the_rate_limit_names_the_wait() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/captcha/getslide"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "errno": 460,
            "data": { "antimainExpireSecond": 42 }
        })))
        .expect(1)
        .mount(&server)
        .await;

    let wire = wire(&server).await;
    let error = captcha::unlock(&wire, None).await.expect_err("refusal");
    assert_eq!(error.kind(), "RateLimited");
    assert!(error.to_string().contains("42s"), "{error}");
}

/// Live proof the headless solver mints a real ticket against the production server. Ignored by
/// default: it hits the network, spends a challenge, and the ticket it earns is IP-bound and
/// expires in 30 minutes. Run with `cargo test --test captcha -- --ignored --nocapture`.
#[tokio::test]
#[ignore = "hits the live terabox.com captcha endpoint"]
async fn live_unlock_mints_a_real_ticket() {
    let endpoints = Endpoints::default(); // https://www.terabox.com
    let wire = WireClient::new(endpoints, None).await.expect("wire client");
    let ticket = captcha::unlock(&wire, None).await.expect("live unlock");
    assert!(!ticket.token.is_empty(), "empty token");
    assert!(ticket.expires_at > 0, "no expiry");
    assert_eq!(
        wire.cookie("captcha_ticket").as_deref(),
        Some(ticket.token.as_str())
    );
    println!(
        "live ticket: {}... expires_at={}",
        &ticket.token[..24],
        ticket.expires_at
    );
}

#[tokio::test]
async fn exhausted_attempts_are_named_not_spun() {
    let server = MockServer::start().await;
    getslide_mock().expect(3).mount(&server).await;
    Mock::given(method("POST"))
        .and(path("/captcha/checkslide"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "errno": 2, "show_msg": "check captcha fail"
        })))
        .expect(3)
        .mount(&server)
        .await;

    let wire = wire(&server).await;
    let error = captcha::unlock(&wire, None).await.expect_err("refusal");
    assert_eq!(error.kind(), "CaptchaUnsolved");
}
