//! Bounded embedded, web, and color-emoji icon sources, prepared off the UI path.
use std::collections::HashMap;
use std::io::Read;
#[cfg(unix)]
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::icon_catalog::{
    ICON_LOGICAL_SIZE_PX, IconFailureReason as Failure, MAX_ENCODED_ICON_BYTES, PreparedIcon,
};
use cosmic_text::{
    Attrs, Buffer, Color, Family, FontSystem, Metrics, Shaping, SwashCache, Wrap, fontdb,
};

type CachedWeb = HashMap<String, (Instant, Result<Arc<Vec<u8>>, Failure>)>;
static WEB_CACHE: OnceLock<Mutex<CachedWeb>> = OnceLock::new();

pub(crate) fn is_rich(reference: &str) -> bool {
    reference.starts_with("lucide:")
        || reference.starts_with("emoji:")
        || reference.starts_with("data:")
        || reference.starts_with("https://")
        || reference.starts_with("http://")
}

pub(crate) fn bytes(reference: &str, allow_network: bool) -> Result<Arc<Vec<u8>>, Failure> {
    if let Some(data) = reference.strip_prefix("data:") {
        let (kind, data) = data.split_once(',').ok_or(Failure::MalformedImage)?;
        if !matches!(
            kind,
            "image/png;base64"
                | "image/jpeg;base64"
                | "image/webp;base64"
                | "image/jxl;base64"
                | "image/svg+xml;base64"
                | "image/svg+xml"
        ) {
            return Err(Failure::UnsupportedFormat);
        }
        let bytes = if kind.ends_with(";base64") {
            decode_base64(data)?
        } else {
            decode_percent(data)?
        };
        if bytes.len() > MAX_ENCODED_ICON_BYTES {
            return Err(Failure::EncodedSourceTooLarge);
        }
        return Ok(Arc::new(bytes));
    }
    let cache = WEB_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some((time, result)) = cache
        .lock()
        .map_err(|_| Failure::SourceUnavailable)?
        .get(reference)
        && time.elapsed() < Duration::from_secs(300)
    {
        return result.clone();
    }
    if !allow_network {
        return Err(Failure::SourceUnavailable);
    }
    let result = download(reference).map(Arc::new);
    let mut cache = cache.lock().map_err(|_| Failure::SourceUnavailable)?;
    // Each encoded entry is bounded to 1 MiB; retain at most 16 entries.
    if cache.len() >= 16 {
        cache.clear();
    }
    cache.insert(reference.to_owned(), (Instant::now(), result.clone()));
    result
}

#[cfg(windows)]
fn download(url: &str) -> Result<Vec<u8>, Failure> {
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return Err(Failure::UnsupportedFormat);
    }
    let agent = ureq::Agent::new_with_config(
        ureq::Agent::config_builder()
            .max_redirects(3)
            .timeout_global(Some(Duration::from_secs(2)))
            .build(),
    );
    let mut response = agent
        .get(url)
        .call()
        .map_err(|_| Failure::SourceUnavailable)?;
    let mut bytes = Vec::new();
    response
        .body_mut()
        .as_reader()
        .take((MAX_ENCODED_ICON_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|_| Failure::SourceUnavailable)?;
    if bytes.len() > MAX_ENCODED_ICON_BYTES {
        return Err(Failure::EncodedSourceTooLarge);
    }
    Ok(bytes)
}

#[cfg(unix)]
fn download(url: &str) -> Result<Vec<u8>, Failure> {
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return Err(Failure::UnsupportedFormat);
    }
    let mut child = Command::new(std::env::var_os("SWIRL_CURL").unwrap_or_else(|| "curl".into()))
        .args([
            "--silent",
            "--fail",
            "--location",
            "--max-redirs",
            "3",
            "--proto",
            "=http,https",
            "--proto-redir",
            "=http,https",
            "--connect-timeout",
            "1",
            "--max-time",
            "2",
            "--max-filesize",
            "1048576",
            "--url",
            url,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| Failure::SourceUnavailable)?;
    let mut bytes = Vec::new();
    let read = child
        .stdout
        .take()
        .ok_or(Failure::SourceUnavailable)?
        .take((MAX_ENCODED_ICON_BYTES + 1) as u64)
        .read_to_end(&mut bytes);
    if read.is_err() || bytes.len() > MAX_ENCODED_ICON_BYTES {
        let _ = child.kill();
        let _ = child.wait();
        return Err(Failure::EncodedSourceTooLarge);
    }
    if !child
        .wait()
        .map_err(|_| Failure::SourceUnavailable)?
        .success()
    {
        return Err(Failure::SourceUnavailable);
    }
    Ok(bytes)
}

fn decode_base64(text: &str) -> Result<Vec<u8>, Failure> {
    if !text.len().is_multiple_of(4) {
        return Err(Failure::MalformedImage);
    }
    let mut result = Vec::new();
    for (index, chunk) in text.as_bytes().chunks_exact(4).enumerate() {
        let mut word = 0_u32;
        let mut padding = 0;
        for byte in chunk {
            let value = match byte {
                b'A'..=b'Z' => byte - b'A',
                b'a'..=b'z' => byte - b'a' + 26,
                b'0'..=b'9' => byte - b'0' + 52,
                b'+' => 62,
                b'/' => 63,
                b'=' => {
                    padding += 1;
                    0
                }
                _ => return Err(Failure::MalformedImage),
            };
            if padding > 0 && *byte != b'=' {
                return Err(Failure::MalformedImage);
            }
            word = (word << 6) | u32::from(value);
        }
        if padding > 2 || (padding > 0 && (index + 1) * 4 != text.len()) {
            return Err(Failure::MalformedImage);
        }
        result.extend_from_slice(&word.to_be_bytes()[1..4 - padding]);
    }
    Ok(result)
}
fn decode_percent(text: &str) -> Result<Vec<u8>, Failure> {
    let mut bytes = text.bytes();
    let mut result = Vec::new();
    while let Some(byte) = bytes.next() {
        if byte == b'%' {
            let high = char::from(bytes.next().ok_or(Failure::MalformedImage)?)
                .to_digit(16)
                .ok_or(Failure::MalformedImage)?;
            let low = char::from(bytes.next().ok_or(Failure::MalformedImage)?)
                .to_digit(16)
                .ok_or(Failure::MalformedImage)?;
            result.push(u8::try_from(high * 16 + low).map_err(|_| Failure::MalformedImage)?);
        } else {
            result.push(byte);
        }
    }
    Ok(result)
}

pub(crate) fn lucide(name: &str, scale: i32) -> Result<PreparedIcon, Failure> {
    static DATABASE: OnceLock<fontdb::Database> = OnceLock::new();
    let glyph = crate::lucide::glyph(name).ok_or(Failure::SourceUnavailable)?;
    let db = DATABASE.get_or_init(|| {
        let mut db = fontdb::Database::new();
        db.load_font_data(crate::lucide::FONT.to_vec());
        db
    });
    font_icon(&glyph.to_string(), scale, db.clone())
}

fn font_icon(text: &str, scale: i32, db: fontdb::Database) -> Result<PreparedIcon, Failure> {
    let family = db
        .faces()
        .next()
        .and_then(|face| face.families.first())
        .map(|(name, _)| name.clone())
        .ok_or(Failure::SourceUnavailable)?;
    let mut fonts = FontSystem::new_with_locale_and_db("en-US".into(), db);
    let side = ICON_LOGICAL_SIZE_PX
        * u32::try_from(scale).map_err(|_| Failure::SourceDimensionsTooLarge)?;
    let font_extent =
        f32::from(u16::try_from(side).map_err(|_| Failure::SourceDimensionsTooLarge)?);
    let mut buffer = Buffer::new(&mut fonts, Metrics::new(font_extent * 0.85, font_extent));
    buffer.set_wrap(&mut fonts, Wrap::None);
    buffer.set_size(&mut fonts, None, None);
    buffer.set_text(
        &mut fonts,
        text,
        &Attrs::new().family(Family::Name(&family)),
        Shaping::Advanced,
        None,
    );
    buffer.shape_until_scroll(&mut fonts, false);
    if buffer
        .layout_runs()
        .flat_map(|run| run.glyphs)
        .any(|glyph| glyph.glyph_id == 0)
    {
        return Err(Failure::MalformedImage);
    }
    let mut samples = Vec::new();
    buffer.draw(
        &mut fonts,
        &mut SwashCache::new(),
        Color::rgb(255, 255, 255),
        |x, y, w, h, color| {
            if color.a() > 0 {
                samples.push((x, y, w, h, color));
            }
        },
    );
    let min_x = samples
        .iter()
        .map(|s| s.0)
        .min()
        .ok_or(Failure::MalformedImage)?;
    let min_y = samples
        .iter()
        .map(|s| s.1)
        .min()
        .ok_or(Failure::MalformedImage)?;
    let max_x = samples
        .iter()
        .map(|s| i64::from(s.0) + i64::from(s.2))
        .max()
        .ok_or(Failure::MalformedImage)?;
    let max_y = samples
        .iter()
        .map(|s| i64::from(s.1) + i64::from(s.3))
        .max()
        .ok_or(Failure::MalformedImage)?;
    let width = max_x - i64::from(min_x);
    let height = max_y - i64::from(min_y);
    let offset_x = (i64::from(side) - width) / 2;
    let offset_y = (i64::from(side) - height) / 2;
    let mut pixels =
        vec![0; usize::try_from(side * side * 4).map_err(|_| Failure::PixelBudgetExceeded)?];
    for (x, y, w, h, color) in samples {
        for dy in 0..h {
            for dx in 0..w {
                let px = i64::from(x - min_x) + i64::from(dx) + offset_x;
                let py = i64::from(y - min_y) + i64::from(dy) + offset_y;
                if px >= 0 && py >= 0 && px < i64::from(side) && py < i64::from(side) {
                    let index = usize::try_from((py * i64::from(side) + px) * 4)
                        .map_err(|_| Failure::PixelBudgetExceeded)?;
                    let a = u16::from(color.a());
                    pixels[index..index + 4].copy_from_slice(&[
                        u8::try_from((u16::from(color.b()) * a) / 255)
                            .expect("premultiplied channel fits byte"),
                        u8::try_from((u16::from(color.g()) * a) / 255)
                            .expect("premultiplied channel fits byte"),
                        u8::try_from((u16::from(color.r()) * a) / 255)
                            .expect("premultiplied channel fits byte"),
                        color.a(),
                    ]);
                }
            }
        }
    }
    PreparedIcon::from_premultiplied_bgra(side, side, pixels).ok_or(Failure::MalformedImage)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn embedded_formats_and_bounds() {
        assert_eq!(decode_base64("YWJj").unwrap(), b"abc");
        assert_eq!(decode_base64("YQ==").unwrap(), b"a");
        assert_eq!(decode_base64("YWI=").unwrap(), b"ab");
        for invalid in ["a", "====", "AA=A", "YQ==YQ=="] {
            assert!(decode_base64(invalid).is_err());
        }
        assert_eq!(decode_percent("%3Csvg%3E").unwrap(), b"<svg>");
        assert!(bytes("data:text/html;base64,YQ==", true).is_err());
    }

    #[test]
    fn additional_raster_data_uris_accept_base64() {
        for mime in ["image/jpeg", "image/webp", "image/jxl"] {
            let reference = format!("data:{mime};base64,YWJj");
            assert_eq!(&**bytes(&reference, false).unwrap(), b"abc");
        }
    }
}
