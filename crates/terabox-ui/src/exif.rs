//! Minimal zero-dependency TIFF/EXIF metadata parser for full-res image previews.
//!
//! Reads IFD0 and the Exif SubIFD (`0x8769`) from the raw bytes returned by
//! `image::ImageDecoder::exif_metadata()`.

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ExifInfo {
    pub make: Option<String>,
    pub model: Option<String>,
    pub lens_make: Option<String>,
    pub lens_model: Option<String>,
    pub body_serial: Option<String>,
    pub lens_serial: Option<String>,
    pub software: Option<String>,
    pub artist: Option<String>,
    pub copyright: Option<String>,
    pub date_taken: Option<String>,
    pub exposure_time: Option<String>,
    pub f_number: Option<String>,
    pub iso: Option<String>,
    pub focal_length: Option<String>,
    pub focal_length_35mm: Option<String>,
    pub exposure_bias: Option<String>,
    pub metering_mode: Option<String>,
    pub flash: Option<String>,
    pub white_balance: Option<String>,
    pub color_space: Option<String>,
}

impl ExifInfo {
    /// One-line summary for the Preview details row (camera, lens, exposure, date).
    pub fn summary_parts(&self) -> Vec<String> {
        let mut out = Vec::new();
        match (&self.make, &self.model) {
            (Some(mk), Some(md)) => {
                if md.to_lowercase().starts_with(&mk.to_lowercase()) {
                    out.push(md.clone());
                } else {
                    out.push(format!("{mk} {md}"));
                }
            }
            (None, Some(md)) => out.push(md.clone()),
            (Some(mk), None) => out.push(mk.clone()),
            (None, None) => {}
        }
        if let Some(lens) = &self.lens_model {
            out.push(lens.clone());
        }
        if let Some(fl) = &self.focal_length {
            if let Some(fl35) = &self.focal_length_35mm {
                out.push(format!("{fl} ({fl35})"));
            } else {
                out.push(fl.clone());
            }
        }
        if let Some(f) = &self.f_number {
            out.push(f.clone());
        }
        if let Some(et) = &self.exposure_time {
            out.push(et.clone());
        }
        if let Some(iso) = &self.iso {
            out.push(format!("ISO {iso}"));
        }
        if let Some(dt) = &self.date_taken {
            out.push(dt.clone());
        }
        out
    }

    /// Detailed key-value rows (serial numbers, processing software, author, shooting modes).
    pub fn detailed_rows(&self) -> Vec<(&'static str, String)> {
        let mut rows = Vec::new();
        if let Some(v) = &self.body_serial {
            rows.push(("Body serial", v.clone()));
        }
        if let Some(v) = &self.lens_make {
            rows.push(("Lens make", v.clone()));
        }
        if let Some(v) = &self.lens_serial {
            rows.push(("Lens serial", v.clone()));
        }
        if let Some(v) = &self.software {
            rows.push(("Software", v.clone()));
        }
        if let Some(v) = &self.artist {
            rows.push(("Artist", v.clone()));
        }
        if let Some(v) = &self.copyright {
            rows.push(("Copyright", v.clone()));
        }
        if let Some(v) = &self.exposure_bias {
            rows.push(("Exposure bias", v.clone()));
        }
        if let Some(v) = &self.metering_mode {
            rows.push(("Metering", v.clone()));
        }
        if let Some(v) = &self.flash {
            rows.push(("Flash", v.clone()));
        }
        if let Some(v) = &self.white_balance {
            rows.push(("White balance", v.clone()));
        }
        if let Some(v) = &self.color_space {
            rows.push(("Color space", v.clone()));
        }
        rows
    }

    pub fn is_empty(&self) -> bool {
        self.summary_parts().is_empty() && self.detailed_rows().is_empty()
    }
}

/// Parse TIFF/EXIF bytes (optionally prefixed by `Exif\0\0`) into [`ExifInfo`].
pub fn parse_exif(raw: &[u8]) -> Option<ExifInfo> {
    let data = raw.strip_prefix(b"Exif\0\0").unwrap_or(raw);
    if data.len() < 8 {
        return None;
    }
    let le = match &data[0..2] {
        b"II" => true,
        b"MM" => false,
        _ => return None,
    };
    if read_u16(data, 2, le)? != 0x002A {
        return None;
    }
    let ifd0_offset = read_u32(data, 4, le)? as usize;

    let mut info = ExifInfo::default();
    let mut exif_subifd: Option<usize> = None;

    visit_ifd(data, ifd0_offset, le, |tag, ty, count, val_off| match tag {
        0x010F => info.make = read_ascii(data, ty, count, val_off),
        0x0110 => info.model = read_ascii(data, ty, count, val_off),
        0x0131 => info.software = read_ascii(data, ty, count, val_off),
        0x0132 if info.date_taken.is_none() => {
            info.date_taken = read_ascii(data, ty, count, val_off);
        }
        0x013B => info.artist = read_ascii(data, ty, count, val_off),
        0x8298 => info.copyright = read_ascii(data, ty, count, val_off),
        0x8769 => {
            exif_subifd = read_u32_val(data, ty, val_off, le).map(|v| v as usize);
        }
        _ => {}
    });

    if let Some(sub_off) = exif_subifd {
        visit_ifd(data, sub_off, le, |tag, ty, count, val_off| match tag {
            0x829A => {
                if let Some((n, d)) = read_urational(data, ty, count, val_off, le) {
                    info.exposure_time = Some(format_exposure_time(n, d));
                }
            }
            0x829D => {
                if let Some((n, d)) = read_urational(data, ty, count, val_off, le)
                    && d > 0
                {
                    let f = n as f64 / d as f64;
                    info.f_number = Some(if (f - f.round()).abs() < 0.05 {
                        format!("f/{f:.0}")
                    } else {
                        format!("f/{f:.1}")
                    });
                }
            }
            0x8827 => {
                if let Some(iso) = read_u16_val(data, ty, val_off, le) {
                    info.iso = Some(iso.to_string());
                } else if let Some(iso) = read_u32_val(data, ty, val_off, le) {
                    info.iso = Some(iso.to_string());
                }
            }
            0x9003 => info.date_taken = read_ascii(data, ty, count, val_off),
            0x9204 => {
                if let Some((n, d)) = read_srational(data, ty, count, val_off, le)
                    && d != 0
                {
                    let ev = n as f64 / d as f64;
                    info.exposure_bias = Some(format!("{ev:+.1} EV"));
                }
            }
            0x9207 => {
                info.metering_mode = read_u16_val(data, ty, val_off, le).and_then(|m| {
                    match m {
                        1 => Some("Average"),
                        2 => Some("Center-weighted"),
                        3 => Some("Spot"),
                        4 => Some("Multi-spot"),
                        5 => Some("Pattern"),
                        6 => Some("Partial"),
                        _ => None,
                    }
                    .map(str::to_string)
                });
            }
            0x9209 => {
                info.flash = read_u16_val(data, ty, val_off, le).map(|f| {
                    if f & 1 == 1 {
                        "Fired".to_string()
                    } else {
                        "Did not fire".to_string()
                    }
                });
            }
            0x920A => {
                if let Some((n, d)) = read_urational(data, ty, count, val_off, le)
                    && d > 0
                {
                    let mm = n as f64 / d as f64;
                    info.focal_length = Some(if (mm - mm.round()).abs() < 0.05 {
                        format!("{mm:.0}mm")
                    } else {
                        format!("{mm:.1}mm")
                    });
                }
            }
            0xA001 => {
                info.color_space = read_u16_val(data, ty, val_off, le).and_then(|cs| {
                    match cs {
                        1 => Some("sRGB"),
                        0xFFFF => Some("Uncalibrated"),
                        _ => None,
                    }
                    .map(str::to_string)
                });
            }
            0xA403 => {
                info.white_balance = read_u16_val(data, ty, val_off, le).and_then(|wb| {
                    match wb {
                        0 => Some("Auto"),
                        1 => Some("Manual"),
                        _ => None,
                    }
                    .map(str::to_string)
                });
            }
            0xA405 => {
                if let Some(mm) = read_u16_val(data, ty, val_off, le)
                    && mm > 0
                {
                    info.focal_length_35mm = Some(format!("{mm}mm eq"));
                }
            }
            0xA431 => info.body_serial = read_ascii(data, ty, count, val_off),
            0xA433 => info.lens_make = read_ascii(data, ty, count, val_off),
            0xA434 => info.lens_model = read_ascii(data, ty, count, val_off),
            0xA435 => info.lens_serial = read_ascii(data, ty, count, val_off),
            _ => {}
        });
    }

    (!info.is_empty()).then_some(info)
}

fn format_exposure_time(n: u32, d: u32) -> String {
    if n == 0 || d == 0 {
        return "—".to_string();
    }
    if n >= d {
        let secs = n as f64 / d as f64;
        if (secs - secs.round()).abs() < 0.05 {
            format!("{secs:.0}s")
        } else {
            format!("{secs:.1}s")
        }
    } else {
        let denom = (d as f64 / n as f64).round().max(1.0) as u32;
        format!("1/{denom}s")
    }
}

fn visit_ifd(data: &[u8], offset: usize, le: bool, mut f: impl FnMut(u16, u16, u32, usize)) {
    let Some(num_entries) = read_u16(data, offset, le) else {
        return;
    };
    let mut pos = offset + 2;
    for _ in 0..num_entries {
        if pos + 12 > data.len() {
            break;
        }
        let Some(tag) = read_u16(data, pos, le) else {
            break;
        };
        let Some(ty) = read_u16(data, pos + 2, le) else {
            break;
        };
        let Some(count) = read_u32(data, pos + 4, le) else {
            break;
        };
        let val_off = pos + 8;
        let resolved_off = if type_size(ty).saturating_mul(count as usize) > 4 {
            match read_u32(data, val_off, le) {
                Some(off) => off as usize,
                None => {
                    pos += 12;
                    continue;
                }
            }
        } else {
            val_off
        };
        f(tag, ty, count, resolved_off);
        pos += 12;
    }
}

fn type_size(ty: u16) -> usize {
    match ty {
        1 | 2 | 6 | 7 => 1,
        3 | 8 => 2,
        4 | 9 | 11 => 4,
        5 | 10 | 12 => 8,
        _ => 0,
    }
}

fn read_u16(data: &[u8], off: usize, le: bool) -> Option<u16> {
    let b: [u8; 2] = data.get(off..off + 2)?.try_into().ok()?;
    Some(if le {
        u16::from_le_bytes(b)
    } else {
        u16::from_be_bytes(b)
    })
}

fn read_u32(data: &[u8], off: usize, le: bool) -> Option<u32> {
    let b: [u8; 4] = data.get(off..off + 4)?.try_into().ok()?;
    Some(if le {
        u32::from_le_bytes(b)
    } else {
        u32::from_be_bytes(b)
    })
}

fn read_i32(data: &[u8], off: usize, le: bool) -> Option<i32> {
    let b: [u8; 4] = data.get(off..off + 4)?.try_into().ok()?;
    Some(if le {
        i32::from_le_bytes(b)
    } else {
        i32::from_be_bytes(b)
    })
}

fn read_u16_val(data: &[u8], ty: u16, off: usize, le: bool) -> Option<u16> {
    if ty == 3 {
        read_u16(data, off, le)
    } else {
        None
    }
}

fn read_u32_val(data: &[u8], ty: u16, off: usize, le: bool) -> Option<u32> {
    if ty == 4 {
        read_u32(data, off, le)
    } else if ty == 3 {
        read_u16(data, off, le).map(u32::from)
    } else {
        None
    }
}

fn read_urational(data: &[u8], ty: u16, count: u32, off: usize, le: bool) -> Option<(u32, u32)> {
    if ty != 5 || count == 0 {
        return None;
    }
    Some((read_u32(data, off, le)?, read_u32(data, off + 4, le)?))
}

fn read_srational(data: &[u8], ty: u16, count: u32, off: usize, le: bool) -> Option<(i32, i32)> {
    if ty != 10 || count == 0 {
        return None;
    }
    Some((read_i32(data, off, le)?, read_i32(data, off + 4, le)?))
}

fn read_ascii(data: &[u8], ty: u16, count: u32, off: usize) -> Option<String> {
    if ty != 2 || count == 0 {
        return None;
    }
    let slice = data.get(off..off.checked_add(count as usize)?)?;
    let trimmed = slice
        .split(|&b| b == 0)
        .next()
        .unwrap_or(slice)
        .trim_ascii();
    if trimmed.is_empty() {
        return None;
    }
    Some(String::from_utf8_lossy(trimmed).trim().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn push_entry(buf: &mut Vec<u8>, tag: u16, ty: u16, count: u32, val: [u8; 4]) {
        buf.extend_from_slice(&tag.to_le_bytes());
        buf.extend_from_slice(&ty.to_le_bytes());
        buf.extend_from_slice(&count.to_le_bytes());
        buf.extend_from_slice(&val);
    }

    #[test]
    fn parses_camera_serial_software_and_exposure_from_exif_ifd() {
        // Minimal little-endian TIFF with IFD0 (Make, Software, ExifOffset) and Exif SubIFD
        // (BodySerialNumber, LensSerialNumber, FNumber, ExposureTime, ISO).
        let mut buf = Vec::new();
        buf.extend_from_slice(b"II");
        buf.extend_from_slice(&0x002Au16.to_le_bytes());
        buf.extend_from_slice(&8u32.to_le_bytes()); // IFD0 at 8

        let ifd0_start = buf.len();
        assert_eq!(ifd0_start, 8);
        let ifd0_entries = 3u16;
        let ifd0_end = ifd0_start + 2 + (ifd0_entries as usize) * 12 + 4;
        let make_bytes = b"Sony\0";
        let sw_bytes = b"Darktable 4.8\0";
        let make_off = ifd0_end as u32;
        let sw_off = make_off + make_bytes.len() as u32;
        let subifd_off = sw_off + sw_bytes.len() as u32;

        buf.extend_from_slice(&ifd0_entries.to_le_bytes());
        push_entry(
            &mut buf,
            0x010F,
            2,
            make_bytes.len() as u32,
            make_off.to_le_bytes(),
        );
        push_entry(
            &mut buf,
            0x0131,
            2,
            sw_bytes.len() as u32,
            sw_off.to_le_bytes(),
        );
        push_entry(&mut buf, 0x8769, 4, 1, subifd_off.to_le_bytes());
        buf.extend_from_slice(&0u32.to_le_bytes()); // next IFD
        buf.extend_from_slice(make_bytes);
        buf.extend_from_slice(sw_bytes);

        assert_eq!(buf.len(), subifd_off as usize);
        let sub_entries = 4u16;
        let sub_end = buf.len() + 2 + (sub_entries as usize) * 12 + 4;
        let body_sn = b"SN-BODY-99\0";
        let lens_sn = b"SN-LENS-42\0";
        let fnum_off = sub_end as u32;
        let body_off = fnum_off + 8;
        let lens_off = body_off + body_sn.len() as u32;

        buf.extend_from_slice(&sub_entries.to_le_bytes());
        push_entry(&mut buf, 0x829D, 5, 1, fnum_off.to_le_bytes());
        push_entry(&mut buf, 0x8827, 3, 1, [0x90, 0x01, 0, 0]); // ISO 400
        push_entry(
            &mut buf,
            0xA431,
            2,
            body_sn.len() as u32,
            body_off.to_le_bytes(),
        );
        push_entry(
            &mut buf,
            0xA435,
            2,
            lens_sn.len() as u32,
            lens_off.to_le_bytes(),
        );
        buf.extend_from_slice(&0u32.to_le_bytes());
        buf.extend_from_slice(&28u32.to_le_bytes()); // f/2.8
        buf.extend_from_slice(&10u32.to_le_bytes());
        buf.extend_from_slice(body_sn);
        buf.extend_from_slice(lens_sn);

        let info = parse_exif(&buf).expect("parse exif");
        assert_eq!(info.make.as_deref(), Some("Sony"));
        assert_eq!(info.software.as_deref(), Some("Darktable 4.8"));
        assert_eq!(info.f_number.as_deref(), Some("f/2.8"));
        assert_eq!(info.iso.as_deref(), Some("400"));
        assert_eq!(info.body_serial.as_deref(), Some("SN-BODY-99"));
        assert_eq!(info.lens_serial.as_deref(), Some("SN-LENS-42"));
        assert!(
            info.detailed_rows()
                .iter()
                .any(|(k, v)| *k == "Body serial" && v == "SN-BODY-99")
        );
        assert!(
            info.detailed_rows()
                .iter()
                .any(|(k, v)| *k == "Software" && v == "Darktable 4.8")
        );
    }

    #[test]
    fn returns_none_for_invalid_exif_header() {
        assert!(parse_exif(b"").is_none());
        assert!(parse_exif(b"NOT_EXIF").is_none());
    }
}
