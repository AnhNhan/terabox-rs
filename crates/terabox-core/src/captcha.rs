//! The anti-bot drag challenge, solved headlessly.
//!
//! TeraBox gates some calls behind a "dragdrop" puzzle: the server refuses until the session
//! presents a `captcha_ticket` earned by dragging a piece into a gap. The challenge is served as
//! an embedded `/anticapt` page and the blocked request is replayed with the ticket; the whole
//! exchange is plain HTTP, so the client runs it without a browser:
//!
//! 1. `GET captcha/getslide?type=dragdrop` answers a `challenge_id`, the gap-punched background
//!    (`master_image`, JPEG data URL) and the piece that fits it (`tile_image`, PNG data URL,
//!    alpha-masked), plus the piece's starting offset `tile_x`/`tile_y` in image pixels.
//! 2. [`Challenge::solve`] finds the gap by template matching and returns the displacement.
//! 3. `POST captcha/checkslide` with `challenge_id`, `delta_x`, `delta_y` answers
//!    `data.capt_token` on success and sets the `captcha_ticket` cookie (30 minutes, bound to
//!    the client IP). `errno 2` means the answer was wrong and the challenge is consumed —
//!    fetch a fresh one. `errno 460` is the rate limit (`data.antimainExpireSecond`).
//!
//! The ticket rides along on later requests as a cookie of the shared jar, and a refused call's
//! `request_id_string` is threaded through as `relation_logid` so the answer binds to that exact
//! request — the same queue-and-replay the desktop engine performs.
//!
//! What this unlocks, live-confirmed: **`passport/login`** answers `errno 460030 "dragdrop"`,
//! and solving it plus replaying the identical login turns that into `code 0` and a session
//! cookie (see [`crate::session`]). The challenge endpoints themselves need no cookies, auth or
//! special headers, and the urlencoded form post is accepted like the page's multipart one, on
//! `www.terabox.com` and `www.1024terabox.com` alike.
//!
//! What it does **not** unlock, also live-confirmed: **`share/transfer`**'s `need verify_v2`
//! (errno 400810/400310) survives a correctly bound, freshly presented ticket. That gate is a
//! check of the request's *dressing* — the desktop common params in
//! [`crate::wire::endpoints::Endpoints::desktop_query`], which the share save now presents as a
//! matter of course. The solve-and-replay stays wired in as a fallback: it is what the desktop
//! flow does when a challenge is raised, and it is the whole fix for the login gate above.
//!
//! Only the `dragdrop` type is solvable; a `rotate` challenge (same errno family, `errmsg`
//! names the type) would need [`crate::captcha`]'s rotate variant, which is not built.

use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine;
use serde::Serialize;

use crate::error::{Result, TeraBoxError};
use crate::wire::WireClient;

/// What a solved challenge earned: the ticket value and when the server expires it.
#[derive(Debug, Clone, Serialize)]
pub struct Ticket {
    /// The `captcha_ticket` cookie value. Already seeded into the wire jar by [`unlock`].
    pub token: String,
    /// Unix seconds; 30 minutes past issue as of this writing.
    pub expires_at: i64,
}

/// How many answer attempts one [`unlock`] makes before giving up. A wrong answer burns only the
/// challenge, not the session, and each retry is a fresh puzzle — but an unsolvable one should
/// surface as `CaptchaUnsolved`, not spin.
pub const ATTEMPTS: u32 = 3;

/// The request id to bind a challenge answer to, out of a refusal that demanded one. The server
/// spells it `request_id_string` (exact digits) with a numeric `request_id` twin; the string wins
/// so a 64-bit id cannot round-trip through a float.
pub fn relay_logid(value: &serde_json::Value) -> Option<String> {
    value
        .get("request_id_string")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| {
            value
                .get("request_id")
                .and_then(|v| v.as_i64())
                .filter(|n| *n != 0)
                .map(|n| n.to_string())
        })
}

/// Fetch, solve and submit challenges until one is accepted, leaving the ticket in the jar.
///
/// `relation_logid` is the server's id of the request that demanded the challenge, when the
/// refusal carried one; the flow passes it through so the ticket is bound to that
/// request. `None` works (live-verified anonymously), and is what a caller without a refusal in
/// hand passes.
pub async fn unlock(wire: &WireClient, relation_logid: Option<&str>) -> Result<Ticket> {
    for attempt in 1..=ATTEMPTS {
        let value = fetch_challenge(wire, relation_logid).await?;
        let (challenge, delta_x, delta_y) = tokio::task::spawn_blocking(move || -> Result<_> {
            let challenge = Challenge::from_value(&value)?;
            let (dx, dy) = challenge.solve();
            Ok((challenge, dx, dy))
        })
        .await
        .map_err(|e| TeraBoxError::Internal(format!("captcha solver join: {e}")))??;
        let answer = submit(wire, &challenge, delta_x, delta_y, relation_logid).await?;
        let errno = answer
            .get("errno")
            .and_then(|v| v.as_i64())
            .ok_or_else(|| TeraBoxError::Internal("checkslide: no errno".to_string()))?;
        match errno {
            0 => {
                let data = answer
                    .get("data")
                    .ok_or_else(|| TeraBoxError::Internal("checkslide: no data".to_string()))?;
                let token = data
                    .get("capt_token")
                    .and_then(|v| v.as_str())
                    .filter(|t| !t.is_empty())
                    .ok_or_else(|| TeraBoxError::Internal("checkslide: no capt_token".to_string()))?
                    .to_string();
                let expires_at = data.get("expire").and_then(|v| v.as_i64()).unwrap_or(0);
                // The response also carries the ticket as a Set-Cookie which the jar absorbs on
                // its own; seeding it explicitly keeps the ticket independent of that header's
                // domain scoping, which does not cover regional hosts outside terabox.com.
                wire.seed(&std::collections::BTreeMap::from([(
                    "captcha_ticket".to_string(),
                    token.clone(),
                )]));
                tracing::debug!(attempt, "anti-bot challenge solved");
                return Ok(Ticket { token, expires_at });
            }
            // Wrong answer: the challenge is consumed, so the loop fetches a fresh one rather
            // than resubmitting an id the server has already voided.
            2 => tracing::debug!(attempt, delta_x, delta_y, "challenge answer refused"),
            other => {
                return Err(TeraBoxError::Server {
                    errno: other,
                    message: "captcha/checkslide refused".to_string(),
                });
            }
        }
    }
    Err(TeraBoxError::CaptchaUnsolved)
}

async fn fetch_challenge(
    wire: &WireClient,
    relation_logid: Option<&str>,
) -> Result<serde_json::Value> {
    let mut query = vec![
        ("type", "dragdrop".to_string()),
        ("lang", "en".to_string()),
        ("platform", "web".to_string()),
        ("_t", millis().to_string()),
    ];
    if let Some(logid) = relation_logid {
        query.push(("relation_logid", logid.to_string()));
    }
    wire.get_json(wire.endpoints.captcha_slide(), &query).await
}

async fn submit(
    wire: &WireClient,
    challenge: &Challenge,
    delta_x: i32,
    delta_y: i32,
    relation_logid: Option<&str>,
) -> Result<serde_json::Value> {
    let mut form = vec![
        ("challenge_id", challenge.id.clone()),
        ("delta_x", delta_x.to_string()),
        ("delta_y", delta_y.to_string()),
        ("type", "dragdrop".to_string()),
        ("lang", "en".to_string()),
        ("platform", "web".to_string()),
    ];
    if let Some(logid) = relation_logid {
        form.push(("relation_logid", logid.to_string()));
    }
    wire.post_form(wire.endpoints.captcha_check(), form).await
}

fn millis() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or_default()
}

/// One fetched challenge: both pictures decoded, the piece's start position, and the gap to find.
pub struct Challenge {
    id: String,
    master: Picture,
    tile: Picture,
    tile_x: u32,
    tile_y: u32,
}

/// Pixels as one f64 plane per channel plus luminance, row-major. f64 because the metrics below
/// accumulate products over ~2k pixels per candidate and ~40k candidates; float rounding must
/// not decide between two neighbouring offsets.
struct Picture {
    width: usize,
    height: usize,
    r: Vec<f64>,
    g: Vec<f64>,
    b: Vec<f64>,
    lum: Vec<f64>,
    /// Tile only: which pixels are the piece (alpha > ½). The master's alpha is uniform.
    mask: Vec<bool>,
}

impl Challenge {
    /// Parse a `getslide` response, decoding both data URLs. The rate limit is named here rather
    /// than in `unlock` because it arrives as an errno like every other refusal.
    pub fn from_value(value: &serde_json::Value) -> Result<Self> {
        let errno = value.get("errno").and_then(|v| v.as_i64());
        match errno {
            Some(0) => {}
            Some(460) => {
                let retry = value
                    .pointer("/data/antimainExpireSecond")
                    .and_then(|v| v.as_i64())
                    .unwrap_or(0);
                // The challenge flow decides its own patience — it is retrying a *puzzle*, not a
                // page walk, and the server answers this code with its own window — but the refusal
                // is a throttle, so it rides the throttle's kind and says the wait it carries.
                return Err(TeraBoxError::RateLimited {
                    endpoint: "captcha/getslide".to_string(),
                    errno: 460,
                    waited_secs: 0,
                    retry_after_secs: (retry > 0).then_some(retry as u64),
                });
            }
            other => {
                return Err(TeraBoxError::Server {
                    errno: other.unwrap_or(-1),
                    message: "captcha/getslide refused".to_string(),
                });
            }
        }
        let data = value
            .get("data")
            .ok_or_else(|| TeraBoxError::Internal("getslide: no data".to_string()))?;
        let field = |name: &str| {
            data.get(name)
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .ok_or_else(|| TeraBoxError::Internal(format!("getslide: data.{name} missing")))
        };
        let number = |name: &str| {
            data.get(name)
                .and_then(|v| v.as_u64())
                .ok_or_else(|| TeraBoxError::Internal(format!("getslide: data.{name} missing")))
        };
        let master = Picture::from_data_url(field("master_image")?)?;
        let tile = Picture::from_data_url(field("tile_image")?)?;
        if tile.width == 0
            || tile.height == 0
            || master.width == 0
            || master.height == 0
            || tile.width > master.width
            || tile.height > master.height
            || master.width > 1024
            || master.height > 1024
        {
            return Err(TeraBoxError::Internal(format!(
                "getslide: invalid dimensions master={}x{}, tile={}x{}",
                master.width, master.height, tile.width, tile.height
            )));
        }
        Ok(Self {
            id: field("challenge_id")?.to_string(),
            master,
            tile,
            tile_x: number("tile_x")? as u32,
            tile_y: number("tile_y")? as u32,
        })
    }

    /// The displacement that carries the tile from its start to the gap, in master-image pixels
    /// — the exact integers `checkslide` asks for.
    ///
    /// Three metrics over every candidate offset, each z-scored across the field and summed:
    ///
    /// - masked NCC on luminance and on each colour channel: the gap is a darkened copy of the
    ///   scene the tile was cut from, and normalised correlation is invariant to that linear
    ///   dimming. Luminance alone demonstrably picks textured look-alikes (a live attempt with
    ///   only it answered `errno 2`); the colour channels disambiguate.
    /// - Sobel-edge density along the tile silhouette's boundary: the gap is outlined, so its
    ///   border is the strongest edge structure of that exact shape in the master.
    ///
    /// Full-grid on purpose: the live master is 300×220 with a ~60px tile, ≈38k candidates —
    /// well under a second in release. A coarse pass would save little and could miss the ±1px
    /// plateau the server still accepts.
    pub fn solve(&self) -> (i32, i32) {
        let candidates = self.score_field();
        let best = candidates
            .iter()
            .max_by(|a, b| {
                a.score
                    .partial_cmp(&b.score)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .expect("at least one candidate");
        (
            best.x as i32 - self.tile_x as i32,
            best.y as i32 - self.tile_y as i32,
        )
    }

    fn score_field(&self) -> Vec<Scored> {
        let edges = sobel(&self.master);
        let ring = boundary_ring(&self.tile);
        let stats = ChannelStats::of(&self.tile);

        let (mw, mh) = (self.master.width, self.master.height);
        let (tw, th) = (self.tile.width, self.tile.height);
        let mut rows = Vec::new();
        for y in 0..=(mh.saturating_sub(th)) {
            for x in 0..=(mw.saturating_sub(tw)) {
                let ncc_lum =
                    masked_ncc(&self.tile, &self.master, &stats.lum, x, y, |p| p.lum_ref());
                let ncc_rgb = (masked_ncc(&self.tile, &self.master, &stats.r, x, y, |p| p.r_ref())
                    + masked_ncc(&self.tile, &self.master, &stats.g, x, y, |p| p.g_ref())
                    + masked_ncc(&self.tile, &self.master, &stats.b, x, y, |p| p.b_ref()))
                    / 3.0;
                let edge = ring_mean(&self.tile, &self.master, &edges, &ring, x, y);
                rows.push(Scored {
                    x,
                    y,
                    ncc_lum,
                    ncc_rgb,
                    edge,
                    score: 0.0,
                });
            }
        }
        // z-score each metric across the field, then rank by the sum: each metric's scale is its
        // own, and only the deviation from this picture's distribution is comparable.
        let zl = scores(&rows, |r| r.ncc_lum);
        let zr = scores(&rows, |r| r.ncc_rgb);
        let ze = scores(&rows, |r| r.edge);
        for (row, (a, (b, c))) in rows
            .iter_mut()
            .zip(zl.into_iter().zip(zr.into_iter().zip(ze)))
        {
            row.score = a + b + c;
        }
        rows
    }
}

struct Scored {
    x: usize,
    y: usize,
    ncc_lum: f64,
    ncc_rgb: f64,
    edge: f64,
    score: f64,
}

/// Per-channel mean and centred deviation of the tile under its mask — constants of the piece,
/// computed once per challenge.
struct ChannelStats {
    lum: ChannelStat,
    r: ChannelStat,
    g: ChannelStat,
    b: ChannelStat,
}

struct ChannelStat {
    /// sqrt(Σ(t−mean)²) over masked pixels; the denominator half of NCC.
    norm: f64,
    /// t − mean per masked pixel, indexed like the tile planes; products against the master
    /// reuse it instead of re-subtracting per candidate.
    centered: Vec<f64>,
    mask_indices: Vec<usize>,
}

impl ChannelStats {
    fn of(tile: &Picture) -> Self {
        Self {
            lum: ChannelStat::new(tile, |p| p.lum_ref()),
            r: ChannelStat::new(tile, |p| p.r_ref()),
            g: ChannelStat::new(tile, |p| p.g_ref()),
            b: ChannelStat::new(tile, |p| p.b_ref()),
        }
    }
}

impl ChannelStat {
    fn new(tile: &Picture, channel: fn(&PlaneRef<'_>) -> f64) -> Self {
        let mask_indices: Vec<usize> = (0..tile.mask.len()).filter(|&i| tile.mask[i]).collect();
        let n = mask_indices.len().max(1) as f64;
        let mean = mask_indices
            .iter()
            .map(|&i| channel(&tile.at(i)))
            .sum::<f64>()
            / n;
        let centered: Vec<f64> = (0..tile.mask.len())
            .map(|i| {
                if tile.mask[i] {
                    channel(&tile.at(i)) - mean
                } else {
                    0.0
                }
            })
            .collect();
        let norm = mask_indices
            .iter()
            .map(|&i| centered[i] * centered[i])
            .sum::<f64>()
            .sqrt();
        Self {
            norm,
            centered,
            mask_indices,
        }
    }
}

/// Borrowed view of one pixel, so a channel extractor is one function pointer for all four planes.
struct PlaneRef<'a> {
    r: &'a f64,
    g: &'a f64,
    b: &'a f64,
    lum: &'a f64,
}

impl Picture {
    fn at(&self, i: usize) -> PlaneRef<'_> {
        PlaneRef {
            r: &self.r[i],
            g: &self.g[i],
            b: &self.b[i],
            lum: &self.lum[i],
        }
    }
}
impl<'a> PlaneRef<'a> {
    fn r_ref(&self) -> f64 {
        *self.r
    }
    fn g_ref(&self) -> f64 {
        *self.g
    }
    fn b_ref(&self) -> f64 {
        *self.b
    }
    fn lum_ref(&self) -> f64 {
        *self.lum
    }
}

/// Normalised cross-correlation of one channel over the masked pixels at offset `(ox, oy)`.
fn masked_ncc(
    tile: &Picture,
    master: &Picture,
    stat: &ChannelStat,
    ox: usize,
    oy: usize,
    channel: fn(&PlaneRef<'_>) -> f64,
) -> f64 {
    let n = stat.mask_indices.len().max(1) as f64;
    let (tw, mw) = (tile.width, master.width);
    // Master mean under the mask first: NCC centres both sides by their own means.
    let master_mean = stat
        .mask_indices
        .iter()
        .map(|&i| channel(&master.at((oy + i / tw) * mw + ox + i % tw)))
        .sum::<f64>()
        / n;
    let mut num = 0.0;
    let mut dm = 0.0;
    for &i in &stat.mask_indices {
        let m = channel(&master.at((oy + i / tw) * mw + ox + i % tw)) - master_mean;
        num += stat.centered[i] * m;
        dm += m * m;
    }
    num / (stat.norm * dm.sqrt() + 1e-9)
}

/// Mean Sobel magnitude along the piece's silhouette boundary at the offset — the gap's outline
/// score. `ring` holds *tile* pixel indices, so they decompose by the tile width; the resulting
/// master coordinate is what indexes the edge map. Pixels that would fall outside the master are
/// skipped, not zero-padded: an offset hanging over the edge must not be rewarded for absent
/// structure.
fn ring_mean(
    tile: &Picture,
    master: &Picture,
    edges: &[f64],
    ring: &[usize],
    ox: usize,
    oy: usize,
) -> f64 {
    let (tw, mw, mh) = (tile.width, master.width, master.height);
    let mut sum = 0.0;
    let mut count = 0usize;
    for &i in ring {
        let (x, y) = (ox + i % tw, oy + i / tw);
        if x < mw && y < mh {
            sum += edges[y * mw + x];
            count += 1;
        }
    }
    if count == 0 { 0.0 } else { sum / count as f64 }
}

/// Sobel gradient magnitude per pixel of the master's luminance plane, centred 3×3 window. The
/// border stays 0 (no wraparound evidence to score).
fn sobel(master: &Picture) -> Vec<f64> {
    let (w, h) = (master.width, master.height);
    let mut out = vec![0.0f64; w * h];
    // (dx, dy) are signed offsets from the centre pixel; usize indexing is guarded by the 1..n-1
    // range so every neighbour is in bounds.
    let at = |lum: &[f64], x: usize, y: usize, dx: i32, dy: i32| {
        lum[((y as i32 + dy) as usize) * w + ((x as i32 + dx) as usize)]
    };
    for y in 1..h.saturating_sub(1) {
        for x in 1..w.saturating_sub(1) {
            let l = &master.lum;
            let gx = at(l, x, y, 1, -1) + 2.0 * at(l, x, y, 1, 0) + at(l, x, y, 1, 1)
                - at(l, x, y, -1, -1)
                - 2.0 * at(l, x, y, -1, 0)
                - at(l, x, y, -1, 1);
            let gy = at(l, x, y, -1, 1) + 2.0 * at(l, x, y, 0, 1) + at(l, x, y, 1, 1)
                - at(l, x, y, -1, -1)
                - 2.0 * at(l, x, y, 0, -1)
                - at(l, x, y, 1, -1);
            out[y * w + x] = (gx * gx + gy * gy).sqrt();
        }
    }
    out
}

/// Indices of the tile's silhouette boundary: mask pixels touching a non-mask pixel, plus
/// non-mask pixels within a 2px box of the mask. The gap outline falls inside this band whether
/// the server draws it just inside or just outside the hole.
fn boundary_ring(tile: &Picture) -> Vec<usize> {
    let (w, h) = (tile.width, tile.height);
    let mut ring = Vec::new();
    for y in 0..h {
        for x in 0..w {
            let i = y * w + x;
            if tile.mask[i] {
                let edge = (-1..=1).any(|dy| {
                    (-1..=1).any(|dx| {
                        let (ny, nx) = (y as i32 + dy, x as i32 + dx);
                        ny < 0
                            || nx < 0
                            || ny >= h as i32
                            || nx >= w as i32
                            || !tile.mask[(ny as usize) * w + nx as usize]
                    })
                });
                if edge {
                    ring.push(i);
                }
            } else {
                let near = (-2..=2).any(|dy| {
                    (-2..=2).any(|dx| {
                        let (ny, nx) = (y as i32 + dy, x as i32 + dx);
                        ny >= 0
                            && nx >= 0
                            && ny < h as i32
                            && nx < w as i32
                            && tile.mask[(ny as usize) * w + nx as usize]
                    })
                });
                if near {
                    ring.push(i);
                }
            }
        }
    }
    ring
}

/// z-scores of `metric` across `rows`, in row order. A constant metric (stddev 0) scores 0
/// everywhere rather than dividing by zero: it then simply does not influence the ranking.
fn scores(rows: &[Scored], metric: fn(&Scored) -> f64) -> Vec<f64> {
    let values: Vec<f64> = rows.iter().map(metric).collect();
    let n = values.len().max(1) as f64;
    let mean = values.iter().sum::<f64>() / n;
    let variance = values.iter().map(|v| (v - mean) * (v - mean)).sum::<f64>() / n;
    let stddev = variance.sqrt();
    if stddev < 1e-12 {
        return vec![0.0; values.len()];
    }
    values.iter().map(|v| (v - mean) / stddev).collect()
}

impl Picture {
    /// Decode a `data:image/<kind>;base64,<payload>` URL. The format after the colon is trusted
    /// to the decoder (`load_from_memory` sniffs), because the server has been seen to label the
    /// master JPEG and the tile PNG, and a re-labelled payload must still decode.
    fn from_data_url(url: &str) -> Result<Self> {
        let payload = url
            .split_once(',')
            .map(|(_, rest)| rest)
            .unwrap_or(url)
            .trim();
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(payload)
            .map_err(|e| {
                TeraBoxError::Internal(format!("captcha image is not valid base64: {e}"))
            })?;
        let image = image::load_from_memory(&bytes)
            .map_err(|e| TeraBoxError::Internal(format!("captcha image undecodable: {e}")))?;
        Ok(Self::from_image(&image))
    }

    fn from_image(image: &image::DynamicImage) -> Self {
        let rgba = image.to_rgba8();
        let (width, height) = (rgba.width() as usize, rgba.height() as usize);
        let mut r = Vec::with_capacity(width * height);
        let mut g = Vec::with_capacity(width * height);
        let mut b = Vec::with_capacity(width * height);
        let mut lum = Vec::with_capacity(width * height);
        let mut mask = Vec::with_capacity(width * height);
        for pixel in rgba.pixels() {
            let [cr, cg, cb, ca] = pixel.0;
            r.push(cr as f64);
            g.push(cg as f64);
            b.push(cb as f64);
            lum.push(0.299 * cr as f64 + 0.587 * cg as f64 + 0.114 * cb as f64);
            mask.push(ca > 128);
        }
        Self {
            width,
            height,
            r,
            g,
            b,
            lum,
            mask,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A deterministic speckle pattern: unique enough per pixel that correlation has exactly one
    /// basin, and reproducible without a fixture file.
    fn speckle(x: u32, y: u32, channel: u32) -> u8 {
        let h =
            x.wrapping_mul(73856093) ^ y.wrapping_mul(19349663) ^ channel.wrapping_mul(83492791);
        (h % 251) as u8
    }

    /// Master with a dimmed, white-outlined gap at `(gap_x, gap_y)`; the tile is the *undimmed*
    /// piece from that spot, exactly the relation the live challenge has.
    fn synthetic(
        master_w: u32,
        master_h: u32,
        tile: u32,
        gap_x: u32,
        gap_y: u32,
        tile_x: u32,
        tile_y: u32,
    ) -> Challenge {
        let mut master = image::RgbImage::new(master_w, master_h);
        for y in 0..master_h {
            for x in 0..master_w {
                let in_gap = x >= gap_x && x < gap_x + tile && y >= gap_y && y < gap_y + tile;
                let on_border = in_gap
                    && (x == gap_x || y == gap_y || x == gap_x + tile - 1 || y == gap_y + tile - 1);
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
        let mut piece = image::RgbaImage::new(tile, tile);
        for y in 0..tile {
            for x in 0..tile {
                piece.put_pixel(
                    x,
                    y,
                    image::Rgba([
                        speckle(gap_x + x, gap_y + y, 0),
                        speckle(gap_x + x, gap_y + y, 1),
                        speckle(gap_x + x, gap_y + y, 2),
                        255,
                    ]),
                );
            }
        }
        Challenge {
            id: "synthetic".to_string(),
            master: Picture::from_image(&image::DynamicImage::ImageRgb8(master)),
            tile: Picture::from_image(&image::DynamicImage::ImageRgba8(piece)),
            tile_x,
            tile_y,
        }
    }

    // Boards are kept small on purpose: `solve` is a full grid pass, exact but O(candidates ×
    // mask), and these run in debug. The algorithm itself is the one the live PoC confirmed on
    // the server's real 300×220/61×61 geometry (see the module header).
    #[test]
    fn solve_reports_the_gap_as_a_displacement_from_the_tile_start() {
        // Tile starts bottom-left, gap sits mid-right: dx positive, dy negative — the sign
        // convention the live checkslide accepted (delta (24,-79) in the PoC).
        let challenge = synthetic(120, 80, 24, 70, 30, 8, 50);
        assert_eq!(challenge.solve(), (62, -20));
    }

    #[test]
    fn solve_handles_the_opposite_diagonal() {
        // Tile starts top-right, gap sits bottom-left: dx negative, dy positive.
        let challenge = synthetic(120, 80, 24, 20, 45, 90, 10);
        assert_eq!(challenge.solve(), (-70, 35));
    }

    fn data_url(image: &image::DynamicImage, format: image::ImageFormat) -> String {
        let mut bytes = Vec::new();
        image
            .write_to(&mut std::io::Cursor::new(&mut bytes), format)
            .expect("encode");
        format!(
            "data:image/{};base64,{}",
            if format == image::ImageFormat::Jpeg {
                "jpeg"
            } else {
                "png"
            },
            base64::engine::general_purpose::STANDARD.encode(bytes)
        )
    }

    #[test]
    fn from_value_decodes_the_live_response_shape() {
        let master = image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
            40,
            30,
            image::Rgb([10, 20, 30]),
        ));
        let tile = image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
            12,
            12,
            image::Rgba([1, 2, 3, 255]),
        ));
        let value = serde_json::json!({
            "errno": 0,
            "data": {
                "challenge_id": "abc123",
                "master_image": data_url(&master, image::ImageFormat::Jpeg),
                "master_width": 40, "master_height": 30,
                "tile_image": data_url(&tile, image::ImageFormat::Png),
                "tile_width": 12, "tile_height": 12,
                "tile_x": 5, "tile_y": 7,
                "relation_logid": "",
            }
        });
        let challenge = Challenge::from_value(&value).expect("parse");
        assert_eq!(challenge.id, "abc123");
        assert_eq!((challenge.tile_x, challenge.tile_y), (5, 7));
        assert_eq!(challenge.master.width, 40);
        assert!(challenge.tile.mask.iter().all(|&m| m));
    }

    #[test]
    fn rate_limit_names_the_wait() {
        let value = serde_json::json!({
            "errno": 460,
            "data": { "antimainExpireSecond": 42 }
        });
        let error = Challenge::from_value(&value).err().expect("a refusal");
        assert_eq!(error.kind(), "RateLimited");
        assert!(error.to_string().contains("42s"), "{error}");
    }

    #[test]
    fn a_refusal_stays_a_server_error() {
        let value = serde_json::json!({"errno": 7, "data": null});
        let error = Challenge::from_value(&value).err().expect("a refusal");
        match error {
            TeraBoxError::Server { errno, .. } => assert_eq!(errno, 7),
            other => panic!("expected Server, got {other:?}"),
        }
    }

    #[test]
    fn oversized_or_inverted_tile_dimensions_are_rejected_without_panic() {
        let small_master = image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
            20,
            20,
            image::Rgb([10, 20, 30]),
        ));
        let wide_tile = image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
            25,
            10,
            image::Rgba([1, 2, 3, 255]),
        ));
        let inverted = serde_json::json!({
            "errno": 0,
            "data": {
                "challenge_id": "inv",
                "master_image": data_url(&small_master, image::ImageFormat::Jpeg),
                "tile_image": data_url(&wide_tile, image::ImageFormat::Png),
                "tile_x": 0, "tile_y": 0,
            }
        });
        assert!(Challenge::from_value(&inverted).is_err());

        let huge_master = image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
            1025,
            16,
            image::Rgb([10, 20, 30]),
        ));
        let ok_tile = image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
            8,
            8,
            image::Rgba([1, 2, 3, 255]),
        ));
        let oversized = serde_json::json!({
            "errno": 0,
            "data": {
                "challenge_id": "big",
                "master_image": data_url(&huge_master, image::ImageFormat::Jpeg),
                "tile_image": data_url(&ok_tile, image::ImageFormat::Png),
                "tile_x": 0, "tile_y": 0,
            }
        });
        assert!(Challenge::from_value(&oversized).is_err());
    }
}
