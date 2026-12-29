//! Local image thumbnail generation for completed downloads and finished run summaries.
//!
//! Runs out-of-band via `spawn_forever` + `spawn_blocking` so 20 Hz transfer progress updates
//! never cancel in-flight decodes, and caches results as data URIs in [`App::thumbs`] under
//! `"local:<path>"` keys.

use std::collections::HashSet;
use std::io::Cursor;
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};

use base64::Engine;
use dioxus_native::prelude::dioxus_vdom::spawn_forever;
use dioxus_native::prelude::*;
use image::ImageDecoder;

use crate::state::App;

pub const LOCAL_THUMB_MAX_DIM: u32 = 96;
pub const MAX_LOCAL_THUMB_BYTES: u64 = 40 * 1024 * 1024;

pub fn local_key(path: &str) -> String {
    format!("local:{path}")
}

pub fn is_local_image(path: &str) -> bool {
    let ext = Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase());
    matches!(
        ext.as_deref(),
        Some("jpg" | "jpeg" | "png" | "webp" | "gif")
    )
}

pub fn render_local_thumb(path: &Path) -> Option<String> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() == 0 || meta.len() > MAX_LOCAL_THUMB_BYTES {
        return None;
    }
    let mut decoder = image::ImageReader::open(path)
        .ok()?
        .with_guessed_format()
        .ok()?
        .into_decoder()
        .ok()?;
    let orientation = decoder
        .orientation()
        .unwrap_or(image::metadata::Orientation::NoTransforms);
    let img = image::DynamicImage::from_decoder(decoder).ok()?;
    let mut thumb = if img.width() > LOCAL_THUMB_MAX_DIM || img.height() > LOCAL_THUMB_MAX_DIM {
        img.resize(
            LOCAL_THUMB_MAX_DIM,
            LOCAL_THUMB_MAX_DIM,
            image::imageops::FilterType::Triangle,
        )
    } else {
        img
    };
    thumb.apply_orientation(orientation);

    let mut buf = Vec::new();
    if thumb.color().has_alpha() {
        thumb
            .write_to(&mut Cursor::new(&mut buf), image::ImageFormat::Png)
            .ok()?;
        Some(format!(
            "data:image/png;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(&buf)
        ))
    } else {
        let rgb = thumb.to_rgb8();
        let mut encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut buf, 80);
        encoder.encode_image(&rgb).ok()?;
        Some(format!(
            "data:image/jpeg;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(&buf)
        ))
    }
}

pub fn enqueue_local_thumbs(app: &App, paths: impl IntoIterator<Item = String>) {
    let mut work: Vec<(String, String)> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    {
        let cached = app.thumbs.peek();
        let mut inflight = app.thumb_inflight.lock().expect("thumb inflight");
        for path in paths {
            if !is_local_image(&path) {
                continue;
            }
            let key = local_key(&path);
            if !seen.insert(key.clone()) {
                continue;
            }
            if cached.contains_key(&key) || !inflight.insert(key.clone()) {
                continue;
            }
            work.push((key, path));
        }
    }
    if work.is_empty() {
        return;
    }

    static LOCAL_THUMB_SEM: OnceLock<Arc<tokio::sync::Semaphore>> = OnceLock::new();
    let sem = LOCAL_THUMB_SEM
        .get_or_init(|| Arc::new(tokio::sync::Semaphore::new(4)))
        .clone();

    let total = work.len();
    let remaining_keys: HashSet<String> = work.iter().map(|(k, _)| k.clone()).collect();
    let remaining = Arc::new(Mutex::new(remaining_keys));
    let cleanup_set = app.thumb_inflight.clone();
    let cleanup_rem = remaining.clone();
    let mut app_thumbs = app.clone();

    spawn_forever(async move {
        struct DropCleanup(Arc<Mutex<HashSet<String>>>, Arc<Mutex<HashSet<String>>>);
        impl Drop for DropCleanup {
            fn drop(&mut self) {
                let mut set = self.0.lock().expect("thumb inflight");
                for k in self.1.lock().expect("remaining thumb keys").iter() {
                    set.remove(k);
                }
            }
        }
        let _guard = DropCleanup(cleanup_set, cleanup_rem);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<(String, Option<String>)>();
        for (key, path) in work {
            let sem = sem.clone();
            let tx = tx.clone();
            tokio::spawn(async move {
                let Ok(_permit) = sem.acquire().await else {
                    return;
                };
                let uri = tokio::task::spawn_blocking(move || render_local_thumb(Path::new(&path)))
                    .await
                    .ok()
                    .flatten();
                let _ = tx.send((key, uri));
            });
        }
        drop(tx);

        let mut done = 0usize;
        let mut batch: Vec<(String, String)> = Vec::new();
        while let Some((key, uri)) = rx.recv().await {
            done += 1;
            app_thumbs
                .thumb_inflight
                .lock()
                .expect("thumb inflight")
                .remove(&key);
            remaining.lock().expect("remaining thumb keys").remove(&key);
            // Record empty sentinel on error/missing file so un-decodable files aren't retried.
            batch.push((key, uri.unwrap_or_default()));
            if (batch.len() >= 8 || done == total) && !batch.is_empty() {
                let mut map = app_thumbs.thumbs.write();
                for (k, v) in batch.drain(..) {
                    App::insert_thumb_map(&mut map, k, v);
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn is_local_image_matches_supported_extensions_case_insensitively() {
        for ok in [
            "/tmp/a.jpg",
            "/tmp/b.JPEG",
            "/tmp/c.Png",
            "/tmp/d.webp",
            "/tmp/e.GIF",
        ] {
            assert!(is_local_image(ok), "expected {ok} to match");
        }
        for bad in [
            "/tmp/a.mp4",
            "/tmp/b.txt",
            "/tmp/noext",
            "/tmp/dir.png/file",
        ] {
            assert!(!is_local_image(bad), "expected {bad} not to match");
        }
    }

    #[test]
    fn render_local_thumb_scales_jpeg_and_preserves_png_alpha() {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("time")
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "terabox_ui_thumbs_test_{}_{}",
            std::process::id(),
            stamp
        ));
        std::fs::create_dir_all(&dir).expect("create temp test dir");

        let jpg_path = dir.join("photo.jpg");
        let jpg_img = image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
            320,
            160,
            image::Rgb([120, 45, 200]),
        ));
        jpg_img
            .write_to(
                &mut std::io::BufWriter::new(std::fs::File::create(&jpg_path).expect("jpg file")),
                image::ImageFormat::Jpeg,
            )
            .expect("write jpg");

        let png_path = dir.join("alpha.png");
        let png_img = image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
            200,
            100,
            image::Rgba([30, 190, 140, 128]),
        ));
        png_img
            .write_to(
                &mut std::io::BufWriter::new(std::fs::File::create(&png_path).expect("png file")),
                image::ImageFormat::Png,
            )
            .expect("write png");

        let empty_path = dir.join("empty.jpg");
        std::fs::write(&empty_path, b"").expect("empty file");
        let text_path = dir.join("not_image.png");
        std::fs::write(&text_path, b"not actually a png").expect("bogus file");

        let jpg_uri = render_local_thumb(&jpg_path).expect("jpg thumb");
        assert!(jpg_uri.starts_with("data:image/jpeg;base64,"));
        let jpg_raw = base64::engine::general_purpose::STANDARD
            .decode(jpg_uri.trim_start_matches("data:image/jpeg;base64,"))
            .expect("decode jpg base64");
        let jpg_decoded = image::load_from_memory(&jpg_raw).expect("decode jpg");
        assert_eq!((jpg_decoded.width(), jpg_decoded.height()), (96, 48));

        let png_uri = render_local_thumb(&png_path).expect("png thumb");
        assert!(png_uri.starts_with("data:image/png;base64,"));
        let png_raw = base64::engine::general_purpose::STANDARD
            .decode(png_uri.trim_start_matches("data:image/png;base64,"))
            .expect("decode png base64");
        let png_decoded = image::load_from_memory(&png_raw).expect("decode png");
        assert_eq!((png_decoded.width(), png_decoded.height()), (96, 48));

        assert_eq!(render_local_thumb(&dir.join("missing.jpg")), None);
        assert_eq!(render_local_thumb(&empty_path), None);
        assert_eq!(render_local_thumb(&text_path), None);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn render_local_thumb_applies_exif_orientation() {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("time")
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "terabox_ui_exif_test_{}_{}",
            std::process::id(),
            stamp
        ));
        std::fs::create_dir_all(&dir).expect("create temp test dir");

        let mut img = image::RgbImage::new(320, 160);
        for (x, _, px) in img.enumerate_pixels_mut() {
            *px = if x < 160 {
                image::Rgb([240, 20, 20])
            } else {
                image::Rgb([20, 20, 240])
            };
        }
        let mut raw_jpg = Vec::new();
        image::DynamicImage::ImageRgb8(img)
            .write_to(&mut Cursor::new(&mut raw_jpg), image::ImageFormat::Jpeg)
            .expect("encode base jpg");
        assert_eq!(&raw_jpg[..2], &[0xFF, 0xD8]);

        // APP1 EXIF segment carrying little-endian IFD0 tag 0x0112 (Orientation = 6, Rotate90).
        const EXIF_APP1: [u8; 36] = [
            0xFF, 0xE1, 0x00, 0x22, b'E', b'x', b'i', b'f', 0x00, 0x00, 0x49, 0x49, 0x2A, 0x00,
            0x08, 0x00, 0x00, 0x00, 0x01, 0x00, 0x12, 0x01, 0x03, 0x00, 0x01, 0x00, 0x00, 0x00,
            0x06, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        ];
        let mut exif_jpg = Vec::with_capacity(raw_jpg.len() + EXIF_APP1.len());
        exif_jpg.extend_from_slice(&raw_jpg[..2]);
        exif_jpg.extend_from_slice(&EXIF_APP1);
        exif_jpg.extend_from_slice(&raw_jpg[2..]);

        let jpg_path = dir.join("portrait_exif.jpg");
        std::fs::write(&jpg_path, &exif_jpg).expect("write exif jpg");

        let uri = render_local_thumb(&jpg_path).expect("exif thumb");
        let decoded_bytes = base64::engine::general_purpose::STANDARD
            .decode(uri.trim_start_matches("data:image/jpeg;base64,"))
            .expect("decode base64");
        let rotated = image::load_from_memory(&decoded_bytes)
            .expect("decode rotated thumb")
            .to_rgb8();

        assert_eq!(rotated.dimensions(), (48, 96));
        let top = rotated.get_pixel(24, 12);
        let bottom = rotated.get_pixel(24, 84);
        assert!(top[0] > 180 && top[2] < 80, "expected red top, got {top:?}");
        assert!(
            bottom[2] > 180 && bottom[0] < 80,
            "expected blue bottom, got {bottom:?}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
