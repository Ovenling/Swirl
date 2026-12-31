//! Offline Twemoji artwork. See scripts/pack-twemoji.py for the archive layout.

use std::io::Read;
use unicode_segmentation::UnicodeSegmentation;

const INDEX: &str = include_str!("../../../assets/twemoji/pages.tsv");
const PARTS: [&[u8]; 2] = [
    include_bytes!("../../../assets/twemoji/a.bin"),
    include_bytes!("../../../assets/twemoji/b.bin"),
];
const PAGE_BYTES: usize = 128 * 1024;

fn page(row: &str) -> Option<Vec<u8>> {
    let mut fields = row.split('\t').skip(1);
    let part: usize = fields.next()?.parse().ok()?;
    let start: usize = fields.next()?.parse().ok()?;
    let size: usize = fields.next()?.parse().ok()?;
    let packed = PARTS.get(part)?.get(start..start.checked_add(size)?)?;
    let mut data = Vec::with_capacity(PAGE_BYTES);
    brotli_decompressor::Decompressor::new(packed, 4096)
        .take(PAGE_BYTES as u64 + 1)
        .read_to_end(&mut data)
        .ok()?;
    (data.len() <= PAGE_BYTES).then_some(data)
}

fn entries(data: &[u8]) -> impl Iterator<Item = (&[u8], &[u8])> {
    // A page is a series of UTF-8 key, NUL, SVG source, NUL records.
    let mut fields = data.split(|byte| *byte == 0);
    std::iter::from_fn(move || Some((fields.next()?, fields.next()?)))
}

/// Match the whole sequence. Only the emoji presentation selector is optional.
/// Never interpret user input as a filename, URL or fragment of another emoji.
pub(super) fn svg(text: &str) -> Option<Vec<u8>> {
    if text.len() > 128 || text.graphemes(true).count() != 1 {
        return None;
    }
    let key = text.replace('\u{fe0f}', "");
    let row = INDEX.lines().find(|row| {
        row.split_once('\t')
            .is_some_and(|(last, _)| key.as_str() <= last)
    })?;
    let data = page(row)?;
    entries(&data).find_map(|(id, svg)| (id == key.as_bytes()).then(|| svg.to_vec()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_is_complete_sorted_and_indexed_by_its_page_boundaries() {
        let mut previous = String::new();
        let mut count = 0;
        for row in INDEX.lines() {
            let data = page(row).unwrap();
            for (id, svg) in entries(&data) {
                let id = std::str::from_utf8(id).unwrap();
                assert!(id > previous.as_str());
                assert!(!id.contains('\u{fe0f}'));
                assert!(!svg.is_empty());
                previous = id.to_owned();
                count += 1;
            }
            assert_eq!(row.split_once('\t').unwrap().0, previous);
        }
        assert_eq!(count, 4009);
    }

    #[test]
    fn optional_selectors_dont_change_artwork_or_split_joined_emoji() {
        for (a, b) in [
            ("⚙️", "⚙"),
            ("🏳️‍🌈", "🏳‍🌈"),
            ("👁️‍🗨️", "👁‍🗨"),
            ("1️⃣", "1⃣"),
            ("🤦‍♂️", "🤦‍♂"),
        ] {
            assert_eq!(svg(a).unwrap(), svg(b).unwrap(), "{a}");
        }
        assert_ne!(svg("🧑🏿‍🚀").unwrap(), svg("🧑‍🚀").unwrap());
        let england = "🏴\u{e0067}\u{e0062}\u{e0065}\u{e006e}\u{e0067}\u{e007f}";
        assert_ne!(svg(england).unwrap(), svg("🏴").unwrap());
    }

    #[test]
    fn missing_artwork_never_matches_a_prefix_or_external_resource() {
        for key in [
            "",
            "ab",
            "🦊🦊",
            "🦊\u{200d}🦊",
            "\u{1faeb}",
            "file:///image.svg",
            "https://example.org/icon.svg",
        ] {
            assert!(svg(key).is_none(), "{key}");
        }
    }
}
