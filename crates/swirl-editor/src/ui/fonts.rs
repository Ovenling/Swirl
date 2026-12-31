//! Select the editor faces once at startup, independently of the menu icon renderer.
use std::path::Path;

use ab_glyph::{Font, FontRef};
use egui::{FontData, FontDefinitions, FontFamily, FontTweak};
use epaint_default_fonts::{EMOJI_ICON, NOTO_EMOJI_REGULAR};

fn read_face(path: &Path, index: u32, monospace: bool) -> Option<FontData> {
    if !path.is_absolute() || !path.is_file() {
        return None;
    }
    let bytes = std::fs::read(path).ok()?;
    // epaint panics on a malformed font or a missing face in a collection.
    let face = FontRef::try_from_slice_and_index(&bytes, index).ok()?;
    if monospace {
        let narrow = face.glyph_id('i');
        let wide = face.glyph_id('W');
        if narrow.0 == 0
            || wide.0 == 0
            || (face.h_advance_unscaled(narrow) - face.h_advance_unscaled(wide)).abs()
                > f32::EPSILON
        {
            return None;
        }
    }
    let mut data = FontData::from_owned(bytes);
    data.index = index;
    Some(data)
}

#[cfg(unix)]
fn system_monospace() -> Option<FontData> {
    use std::{ffi::OsStr, os::unix::ffi::OsStrExt, process::Command};

    // Ask Fontconfig for the user's actual monospace face, including its
    // collection index. A portable installation can run without fc-match.
    let output = Command::new("fc-match")
        .args(["-f", "%{index}\\n%{file}", "monospace"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let (index, path) = output
        .stdout
        .split_at(output.stdout.iter().position(|b| *b == b'\n')?);
    let index: u32 = std::str::from_utf8(index).ok()?.parse().ok()?;
    // Fontconfig stores a variable font's named instance in the upper bits.
    read_face(
        Path::new(OsStr::from_bytes(&path[1..])),
        index & 0xffff,
        true,
    )
}

#[cfg(windows)]
fn system_monospace() -> Option<FontData> {
    let directory = std::path::PathBuf::from(std::env::var_os("WINDIR")?).join("Fonts");
    ["consola.ttf", "CascadiaMono.ttf", "cour.ttf"]
        .iter()
        .find_map(|name| read_face(&directory.join(name), 0, true))
}

pub(super) fn install(context: &egui::Context) {
    let interface = std::env::var_os("SWIRL_FONT")
        .and_then(|path| read_face(Path::new(&path), 0, false))
        .unwrap_or_else(|| FontData::from_static(swirl_daemon::INTER_REGULAR));
    context.set_fonts(definitions(interface, system_monospace()));
}

pub(super) fn definitions(interface: FontData, monospace: Option<FontData>) -> FontDefinitions {
    let mut fonts = FontDefinitions::empty();
    super::lucide::register(&mut fonts);
    fonts.font_data.insert("interface".into(), interface.into());
    let mut text = vec!["interface".to_owned()];
    // Preserve egui's fallback order and relative sizes for inline symbols.
    for (name, bytes, scale) in [
        ("NotoEmoji-Regular", NOTO_EMOJI_REGULAR, 0.81),
        ("emoji-icon-font", EMOJI_ICON, 0.90),
    ] {
        let data = FontData::from_static(bytes).tweak(FontTweak {
            scale,
            ..Default::default()
        });
        fonts.font_data.insert(name.into(), data.into());
        text.push(name.into());
    }
    fonts
        .families
        .insert(FontFamily::Proportional, text.clone());
    if let Some(face) = monospace {
        fonts.font_data.insert("system-mono".into(), face.into());
        text.insert(0, "system-mono".into());
    }
    fonts.families.insert(FontFamily::Monospace, text);
    ovenling_ui::register_section_font(
        &mut fonts,
        FontData::from_static(include_bytes!(
            "../../../../assets/fonts/inter/Inter-SemiBold.ttf"
        )),
    );
    fonts
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_and_shortcuts_work_without_system_fonts() {
        assert!(FontDefinitions::builtin_font_names().is_empty());
        let fonts = definitions(FontData::from_static(swirl_daemon::INTER_REGULAR), None);
        for family in [FontFamily::Proportional, FontFamily::Monospace] {
            assert_eq!(
                fonts.families[&family],
                ["interface", "NotoEmoji-Regular", "emoji-icon-font"]
            );
        }
        let context = egui::Context::default();
        context.set_fonts(fonts);
        let _ = context.run(egui::RawInput::default(), |ctx| {
            ctx.fonts_mut(|fonts| {
                for id in [
                    egui::FontId::proportional(14.),
                    egui::FontId::monospace(14.),
                ] {
                    assert!(fonts.has_glyphs(&id, "Ctrl+Ю😀👁"));
                }
            });
        });
    }

    #[test]
    fn an_installed_monospace_only_overrides_the_shortcut_family() {
        let Some(face) = system_monospace() else {
            return;
        };
        let fonts = definitions(
            FontData::from_static(swirl_daemon::INTER_REGULAR),
            Some(face),
        );
        assert_eq!(fonts.families[&FontFamily::Proportional][0], "interface");
        assert_eq!(fonts.families[&FontFamily::Monospace][0], "system-mono");
        assert_eq!(
            fonts.families[&FontFamily::Monospace][1..],
            fonts.families[&FontFamily::Proportional]
        );
    }
}
