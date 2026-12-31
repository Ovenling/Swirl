//! Bundled Lucide font and the matching upstream name-to-glyph catalog.
use std::{collections::BTreeMap, sync::OnceLock};

/// Official lucide-static 1.52.0 font, shared by menus and editor controls.
pub static FONT: &[u8] = include_bytes!("../../../assets/fonts/lucide/lucide.ttf");

fn catalog() -> &'static BTreeMap<&'static str, char> {
    static CATALOG: OnceLock<BTreeMap<&'static str, char>> = OnceLock::new();
    CATALOG.get_or_init(|| {
        serde_json::from_str(include_str!("../../../assets/fonts/lucide/codepoints.json"))
            .expect("bundled Lucide codepoints must be valid")
    })
}

/// All bundled icon names and aliases, sorted for the editor's chooser.
#[must_use]
pub fn icons() -> impl ExactSizeIterator<Item = (&'static str, char)> {
    catalog().iter().map(|(&name, &glyph)| (name, glyph))
}

/// Finds an exact Lucide icon name without filesystem or network access.
#[must_use]
pub fn glyph(name: &str) -> Option<char> {
    catalog().get(name).copied()
}

#[cfg(test)]
mod tests {
    use super::*;
    use cosmic_text::{FontSystem, fontdb};

    #[test]
    fn every_bundled_name_has_artwork_in_the_matching_font() {
        let mut db = fontdb::Database::new();
        db.load_font_data(FONT.to_vec());
        let face = db.faces().next().unwrap().id;
        let mut fonts = FontSystem::new_with_locale_and_db("en-US".into(), db);
        let font = fonts.get_font(face, fontdb::Weight::NORMAL).unwrap();
        let charmap = font.as_swash().charmap();
        for (name, glyph) in icons() {
            assert_ne!(charmap.map(glyph), 0, "missing Lucide artwork: {name}");
        }
    }
}
