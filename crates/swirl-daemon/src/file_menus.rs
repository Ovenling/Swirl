//! Resolve configured radial menus against a local file selection.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use unicode_segmentation::UnicodeSegmentation;

use crate::config::{MAX_LABEL_BYTES, MAX_LABEL_GRAPHEMES, MenuSnapshot};

/// Maximum time to collect paths while the file drop target is invisible.
pub(crate) const FILE_OFFER_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(16);

/// Categories available in a file-selection rule.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "camelCase")]
pub enum FileKind {
    Image,
    Video,
    Audio,
    Other,
}

impl FileKind {
    fn from_path(path: &Path) -> Self {
        let extension = path
            .extension()
            .and_then(|extension| extension.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase();
        match extension.as_str() {
            "apng" | "arw" | "avif" | "bmp" | "cr2" | "cr3" | "dng" | "exr" | "gif" | "heic"
            | "heif" | "ico" | "j2k" | "jp2" | "jpeg" | "jpg" | "jxl" | "nef" | "orf" | "png"
            | "pnm" | "ppm" | "psd" | "raf" | "raw" | "rw2" | "svg" | "tga" | "tif" | "tiff"
            | "webp" => Self::Image,
            "3gp" | "avi" | "flv" | "m2ts" | "m4v" | "mkv" | "mov" | "mp4" | "mpeg" | "mpg"
            | "mts" | "ogv" | "vob" | "webm" | "wmv" => Self::Video,
            "aac" | "aif" | "aiff" | "alac" | "ape" | "flac" | "m4a" | "mp3" | "oga" | "ogg"
            | "opus" | "wav" | "wma" => Self::Audio,
            _ => Self::Other,
        }
    }

    fn count_label(self, count: usize) -> String {
        let noun = match self {
            Self::Image => "image",
            Self::Video => "video",
            Self::Audio => "audio file",
            Self::Other => "other file",
        };
        counted(count, noun)
    }
}

/// File-selection rule stored in a menu document.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub struct RawFileSelection {
    /// Match every local file, including unrecognized kinds.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub all: bool,
    /// Match a group that contains every named kind and no other kinds.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub kinds: Vec<FileKind>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum FileRule {
    All,
    Kinds(BTreeSet<FileKind>),
}

impl TryFrom<&RawFileSelection> for FileRule {
    type Error = ();

    fn try_from(raw: &RawFileSelection) -> Result<Self, Self::Error> {
        match (raw.all, raw.kinds.is_empty()) {
            (true, true) => Ok(Self::All),
            (false, false) => {
                let kinds: BTreeSet<FileKind> = raw.kinds.iter().copied().collect();
                (kinds.len() == raw.kinds.len())
                    .then_some(Self::Kinds(kinds))
                    .ok_or(())
            }
            _ => Err(()),
        }
    }
}

/// One menu with the exact files its actions may receive.
#[derive(Clone, Debug, PartialEq)]
pub struct FileMenu {
    /// Original menu with its configured layout, theme and item positions.
    pub snapshot: Arc<MenuSnapshot>,
    /// Paths in the order supplied by the drag source or caller.
    pub paths: Vec<PathBuf>,
    /// Caption for a sector in the chooser.
    pub label: String,
    /// Caption for action feedback, for example `3 images`.
    pub selection_label: String,
}

/// Initial view for a file selection.
#[derive(Clone, Debug, PartialEq)]
pub enum FileMenus {
    /// A single menu covers the entire selection.
    Direct(FileMenu),
    /// Choose between equally specific menus or menus covering different groups.
    Chooser {
        /// Summary of the entire selection, including unmatched files.
        title: String,
        /// Eligible menus in lexical ID order, with generic options at the end.
        choices: Vec<FileMenu>,
    },
}

struct FileSelection<'a> {
    paths: &'a [PathBuf],
    classified: Vec<(FileKind, &'a PathBuf)>,
    counts: BTreeMap<FileKind, usize>,
    kinds: BTreeSet<FileKind>,
}

impl<'a> FileSelection<'a> {
    fn new(paths: &'a [PathBuf]) -> Option<Self> {
        if paths.is_empty() || paths.iter().any(|path| !path.is_absolute()) {
            return None;
        }
        let mut counts = BTreeMap::new();
        let classified = paths
            .iter()
            .map(|path| {
                let kind = FileKind::from_path(path);
                *counts.entry(kind).or_insert(0) += 1;
                (kind, path)
            })
            .collect();
        let kinds = counts.keys().copied().collect();
        Some(Self {
            paths,
            classified,
            counts,
            kinds,
        })
    }

    fn typed_menu(&self, snapshot: &Arc<MenuSnapshot>, kinds: &BTreeSet<FileKind>) -> FileMenu {
        let paths: Vec<_> = self
            .classified
            .iter()
            .filter(|(kind, _)| kinds.contains(kind))
            .map(|(_, path)| (*path).clone())
            .collect();
        FileMenu {
            label: file_label(&snapshot.label, &format!(" ({})", paths.len())),
            selection_label: summarize(&self.counts, kinds, false),
            snapshot: Arc::clone(snapshot),
            paths,
        }
    }

    fn all_files_menu(
        &self,
        snapshot: &Arc<MenuSnapshot>,
        file_count: &str,
        multiple: bool,
    ) -> FileMenu {
        FileMenu {
            snapshot: Arc::clone(snapshot),
            paths: self.paths.to_vec(),
            label: if multiple {
                file_label(&format!("All {file_count} · {}", snapshot.label), "")
            } else {
                format!("All {file_count}")
            },
            selection_label: file_count.to_owned(),
        }
    }
}

pub(crate) fn resolve_named(
    rule: &FileRule,
    snapshot: &Arc<MenuSnapshot>,
    paths: &[PathBuf],
) -> Option<FileMenu> {
    let selection = FileSelection::new(paths)?;
    match rule {
        FileRule::All => {
            Some(selection.all_files_menu(snapshot, &counted(paths.len(), "file"), false))
        }
        FileRule::Kinds(kinds) if *kinds == selection.kinds => {
            Some(selection.typed_menu(snapshot, kinds))
        }
        FileRule::Kinds(_) => None,
    }
}

pub(crate) fn resolve(
    rules: &BTreeMap<String, FileRule>,
    menus: &BTreeMap<String, Arc<MenuSnapshot>>,
    paths: &[PathBuf],
) -> Option<FileMenus> {
    if rules.is_empty() {
        return None;
    }

    let selection = FileSelection::new(paths)?;
    let mut exact = Vec::new();
    let mut subsets = Vec::new();
    let mut generic = Vec::new();
    for (id, rule) in rules {
        match rule {
            FileRule::Kinds(kinds) if *kinds == selection.kinds => exact.push((&menus[id], kinds)),
            FileRule::Kinds(kinds) if kinds.is_subset(&selection.kinds) => {
                subsets.push((&menus[id], kinds));
            }
            FileRule::All => generic.push(&menus[id]),
            FileRule::Kinds(_) => {}
        }
    }

    let typed_choice = |(snapshot, kinds)| selection.typed_menu(snapshot, kinds);
    if !exact.is_empty() {
        let typed_count = exact.len();
        let choices = exact.into_iter().map(typed_choice).collect();
        return complete(
            summarize(&selection.counts, &selection.kinds, false),
            choices,
            typed_count,
        );
    }

    let multiple_generic = generic.len() > 1;
    let file_count = counted(paths.len(), "file");
    let generic_choices = generic
        .into_iter()
        .map(|snapshot| selection.all_files_menu(snapshot, &file_count, multiple_generic));
    if subsets.is_empty() {
        let choices = generic_choices.collect();
        return complete(file_count, choices, 0);
    }

    let covered: BTreeSet<_> = subsets
        .iter()
        .flat_map(|(_, kinds)| kinds.iter().copied())
        .collect();
    let typed_count = subsets.len();
    let mut choices: Vec<_> = subsets
        .into_iter()
        .map(typed_choice)
        .chain(generic_choices)
        .collect();
    distinguish_titles(&mut choices, typed_count);
    Some(FileMenus::Chooser {
        title: summarize(&selection.counts, &covered, true),
        choices,
    })
}

fn complete(title: String, mut choices: Vec<FileMenu>, typed_count: usize) -> Option<FileMenus> {
    match choices.len() {
        0 => None,
        1 => choices.pop().map(FileMenus::Direct),
        _ => {
            distinguish_titles(&mut choices, typed_count);
            Some(FileMenus::Chooser { title, choices })
        }
    }
}

fn distinguish_titles(choices: &mut [FileMenu], typed_count: usize) {
    let mut label_counts = BTreeMap::new();
    for choice in choices.iter() {
        *label_counts.entry(choice.label.clone()).or_insert(0) += 1;
    }
    for (index, choice) in choices.iter_mut().enumerate() {
        if label_counts[&choice.label] > 1 {
            let id = &choice.snapshot.menu.id;
            let short_id = truncate_label(id, 24, 24);
            let marker = if short_id == id {
                format!(" · {id}")
            } else {
                format!(" · {short_id}… #{}", index + 1)
            };
            choice.label = if index < typed_count {
                file_label(
                    &choice.snapshot.label,
                    &format!(" ({}){marker}", choice.paths.len()),
                )
            } else {
                file_label(&choice.label, &marker)
            };
        }
    }
}

/// Keep a generated label within the renderer's size limits, preserving the
/// count or other contextual text in its suffix before shortening the label.
pub(crate) fn file_label(label: &str, suffix: &str) -> String {
    const ELLIPSIS: &str = "…";
    let suffix_graphemes = suffix.graphemes(true).count();
    if suffix.len() >= MAX_LABEL_BYTES || suffix_graphemes >= MAX_LABEL_GRAPHEMES {
        return truncate_label(suffix.trim_start(), MAX_LABEL_BYTES, MAX_LABEL_GRAPHEMES)
            .to_owned();
    }
    let bytes = MAX_LABEL_BYTES - suffix.len();
    let graphemes = MAX_LABEL_GRAPHEMES - suffix_graphemes;
    if label.len() <= bytes && label.graphemes(true).count() <= graphemes {
        return [label, suffix].concat();
    }
    if bytes < ELLIPSIS.len() {
        return suffix.trim_start().to_owned();
    }
    let prefix = truncate_label(label, bytes - ELLIPSIS.len(), graphemes - 1);
    [prefix, ELLIPSIS, suffix].concat()
}

fn truncate_label(text: &str, bytes: usize, graphemes: usize) -> &str {
    let end = text
        .grapheme_indices(true)
        .take(graphemes)
        .map(|(index, grapheme)| index + grapheme.len())
        .take_while(|end| *end <= bytes)
        .last()
        .unwrap_or(0);
    &text[..end]
}

fn summarize(
    counts: &BTreeMap<FileKind, usize>,
    included: &BTreeSet<FileKind>,
    show_unmatched: bool,
) -> String {
    let mut parts = Vec::new();
    let mut other = 0;
    for (&kind, &count) in counts {
        if included.contains(&kind) {
            if kind == FileKind::Other {
                other += count;
            } else {
                parts.push(kind.count_label(count));
            }
        } else if show_unmatched {
            other += count;
        }
    }
    if other != 0 {
        parts.push(FileKind::Other.count_label(other));
    }
    parts.join(" · ")
}

fn counted(count: usize, noun: &str) -> String {
    let plural = if count == 1 { "" } else { "s" };
    format!("{count} {noun}{plural}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{ConfigError, RawConfig, ValidatedConfig};
    use swirl_core::menu::ItemAngle;

    const MAIN: &str = r#"
schemaVersion = 1
defaultMenu = "main"

[[menus]]
id = "main"
label = "Main"

[[menus.items]]
id = "ordinary-action"
label = "Ordinary action"
action = { type = "exec", argv = ["true"] }
"#;

    fn menu(id: &str, label: &str, rule: &str) -> String {
        format!(
            r#"
[[menus]]
id = "{id}"
label = "{label}"
fileSelection = {{ {rule} }}

[[menus.items]]
id = "{id}-action"
label = "Action"
angle = 0.0
action = {{ type = "exec", argv = ["true"] }}
"#
        )
    }

    fn paths<const N: usize>(paths: [&str; N]) -> [PathBuf; N] {
        #[cfg(unix)]
        {
            paths.map(PathBuf::from)
        }
        #[cfg(windows)]
        {
            paths.map(|path| PathBuf::from(format!("C:{path}")))
        }
    }

    #[test]
    fn one_whole_selection_match_keeps_its_original_menu() {
        let source = format!(
            "{MAIN}{}{}",
            menu("images", "Images", r#"kinds = ["image"]"#),
            menu("all", "General", "all = true")
        );
        let config = ValidatedConfig::parse(&source).unwrap();
        let files = paths(["/tmp/second.JPG", "/tmp/first.webp"]);
        let FileMenus::Direct(choice) = config.file_menus(&files).unwrap() else {
            panic!("expected a direct menu");
        };
        assert!(Arc::ptr_eq(
            &choice.snapshot,
            &config.menu("images").unwrap()
        ));
        assert_eq!(choice.paths, files);
        assert_eq!(choice.selection_label, "2 images");
        assert_eq!(choice.snapshot.menu.items[0].angle(), ItemAngle::new(0.0));
    }

    #[test]
    fn named_menus_select_independently_when_their_rules_tie() {
        let source = format!(
            "{MAIN}{}{}",
            menu("edit-photos", "Edit Photos", r#"kinds = ["image"]"#),
            menu("export-photos", "Export Photos", r#"kinds = ["image"]"#),
        );
        let config = ValidatedConfig::parse(&source).unwrap();
        let files = paths(["/tmp/second.JPG", "/tmp/first.webp"]);
        assert!(matches!(
            config.file_menus(&files),
            Some(FileMenus::Chooser { choices, .. }) if choices.len() == 2
        ));
        for (id, label) in [
            ("edit-photos", "Edit Photos (2)"),
            ("export-photos", "Export Photos (2)"),
        ] {
            assert!(config.has_file_menu(id));
            let choice = config.file_menu(id, &files).unwrap();
            assert!(Arc::ptr_eq(&choice.snapshot, &config.menu(id).unwrap()));
            assert_eq!(choice.paths, files);
            assert_eq!(choice.label, label);
            assert_eq!(choice.selection_label, "2 images");
        }
        for id in ["main", "unknown"] {
            assert!(!config.has_file_menu(id));
            assert!(config.file_menu(id, &files).is_none());
        }
    }

    #[test]
    fn named_rules_match_the_whole_selection() {
        let source = format!(
            "{MAIN}{}{}{}",
            menu("photos", "Photos", r#"kinds = ["image"]"#),
            menu("mixed", "Mixed", r#"kinds = ["video", "image"]"#),
            menu("all", "All", "all = true"),
        );
        let config = ValidatedConfig::parse(&source).unwrap();
        let files = paths(["/tmp/clip.mov", "/tmp/cover.png"]);
        assert!(config.file_menu("photos", &files).is_none());
        assert!(config.file_menu("photos", &files[..1]).is_none());
        assert!(config.file_menu("mixed", &files[1..]).is_none());
        let mixed = config.file_menu("mixed", &files).unwrap();
        assert_eq!(mixed.paths, files);
        assert_eq!(mixed.selection_label, "1 image · 1 video");

        let all = config.file_menu("all", &files).unwrap();
        assert_eq!(all.paths, files);
        assert_eq!(all.selection_label, "2 files");
        assert!(config.file_menu("all", &paths(["/tmp/README"])).is_some());
        assert!(config.file_menu("all", &paths(["relative.png"])).is_none());
        assert!(config.file_menu("all", &[]).is_none());
    }

    #[test]
    fn mixed_selection_keeps_subsets_and_all_files_in_source_order() {
        let source = format!(
            "{MAIN}{}{}{}",
            menu("videos", "Videos", r#"kinds = ["video"]"#),
            menu("images", "Images", r#"kinds = ["image"]"#),
            menu("all", "General", "all = true"),
        );
        let config = ValidatedConfig::parse(&source).unwrap();
        let files = paths([
            "/tmp/clip.mov",
            "/tmp/banner.png",
            "/tmp/cover.jxl",
            "/tmp/trailer.MP4",
            "/tmp/photo.jpeg",
        ]);
        let FileMenus::Chooser { title, choices } = config.file_menus(&files).unwrap() else {
            panic!("expected a chooser for different kinds");
        };
        assert_eq!(title, "3 images · 2 videos");
        assert_eq!(choices[0].label, "Images (3)");
        assert!(
            choices[0]
                .paths
                .iter()
                .eq([&files[1], &files[2], &files[4]])
        );
        assert_eq!(choices[0].selection_label, "3 images");
        assert_eq!(choices[1].label, "Videos (2)");
        assert!(choices[1].paths.iter().eq([&files[0], &files[3]]));
        assert_eq!(choices[1].selection_label, "2 videos");
        assert_eq!(choices[2].label, "All 5 files");
        assert_eq!(choices[2].paths, files);
    }

    #[test]
    fn an_unmatched_file_stays_in_the_title_and_no_all_sector_is_invented() {
        let source = format!("{MAIN}{}", menu("images", "Images", r#"kinds = ["image"]"#));
        let config = ValidatedConfig::parse(&source).unwrap();
        let files = paths(["/tmp/a.jpg", "/tmp/b.avif", "/tmp/video.mp4", "/tmp/c.png"]);
        let FileMenus::Chooser { title, choices } = config.file_menus(&files).unwrap() else {
            panic!("expected a chooser for a partial match");
        };
        assert_eq!(title, "3 images · 1 other file");
        assert_eq!(choices.len(), 1);
        assert!(
            choices[0]
                .paths
                .iter()
                .eq([&files[0], &files[1], &files[3]])
        );
        assert!(config.file_menus(&paths(["/tmp/clip.mov"])).is_none());
        assert!(config.file_menus(&paths(["relative.jpg"])).is_none());
    }

    #[test]
    fn explicit_mixed_rules_override_the_subset_chooser_and_ties_remain_choices() {
        let mut source = format!(
            "{MAIN}{}{}{}{}",
            menu("images", "Images", r#"kinds = ["image"]"#),
            menu("videos", "Videos", r#"kinds = ["video"]"#),
            menu("all", "General", "all = true"),
            menu("z-slideshow", "Slideshow", r#"kinds = ["video", "image"]"#),
        );
        let files = paths(["/tmp/image.jpg", "/tmp/video.mp4"]);
        let config = ValidatedConfig::parse(&source).unwrap();
        let FileMenus::Direct(choice) = config.file_menus(&files).unwrap() else {
            panic!("expected the explicit mixed menu");
        };
        assert_eq!(choice.snapshot.menu.id, "z-slideshow");
        assert_eq!(choice.paths, files);
        assert_eq!(choice.selection_label, "1 image · 1 video");

        source.push_str(&menu(
            "a-collage",
            "Collage",
            r#"kinds = ["image", "video"]"#,
        ));
        let config = ValidatedConfig::parse(&source).unwrap();
        let FileMenus::Chooser { title, choices } = config.file_menus(&files).unwrap() else {
            panic!("the equal rules must remain separate choices");
        };
        assert_eq!(title, "1 image · 1 video");
        assert_eq!(choices.len(), 2);
        assert_eq!(choices[0].snapshot.menu.id, "a-collage");
        assert_eq!(choices[1].snapshot.menu.id, "z-slideshow");
        assert!(choices.iter().all(|choice| choice.paths == files));
    }

    #[test]
    fn file_rules_survive_serialization_and_require_file_context() {
        let source = format!(
            "{MAIN}{}",
            menu("other", "Documents and other files", r#"kinds = ["other"]"#)
        );
        let raw: RawConfig = toml::from_str(&source).unwrap();
        let generated: RawConfig = toml::from_str(&toml::to_string(&raw).unwrap()).unwrap();
        assert_eq!(generated, raw);
        let config = crate::config::validate_raw_config(generated).unwrap();
        let files = paths(["/tmp/document.pdf", "/tmp/README"]);
        let FileMenus::Direct(choice) = config.file_menus(&files).unwrap() else {
            panic!("expected a menu for unclassified file names");
        };
        assert_eq!(choice.selection_label, "2 other files");
        let pointer = crate::conditions::tests::pointer(0.0, 0.0);
        assert_eq!(config.resolve_menu("other", None, &pointer), None);
        assert_eq!(config.resolve_menu("main", None, &pointer), Some("main"));
    }

    #[test]
    fn long_labels_fit_without_losing_file_counts_or_choice_identity() {
        let repeated = "a".repeat(MAX_LABEL_GRAPHEMES - 1);
        let source = format!(
            "{MAIN}{}{}",
            menu("images-a", &format!("{repeated}A"), r#"kinds = ["image"]"#),
            menu("images-b", &format!("{repeated}B"), r#"kinds = ["image"]"#),
        );
        let config = ValidatedConfig::parse(&source).unwrap();
        let FileMenus::Chooser { choices, .. } = config.file_menus(&paths(["/tmp/a.png"])).unwrap()
        else {
            panic!("expected choices for distinct menus with long labels");
        };
        assert!(choices[0].label.ends_with(" (1) · images-a"));
        assert!(choices[1].label.ends_with(" (1) · images-b"));
        assert!(choices.iter().all(|choice| {
            choice.label.graphemes(true).count() <= MAX_LABEL_GRAPHEMES
                && choice.label.len() <= MAX_LABEL_BYTES
        }));

        let family = "👨‍👩‍👧‍👦";
        let label = file_label(&family.repeat(16), " 2 images");
        assert!(label.len() <= MAX_LABEL_BYTES);
        assert!(label.ends_with("… 2 images"));
        let prefix = label.strip_suffix("… 2 images").unwrap();
        assert!(prefix.graphemes(true).all(|g| g == family));
    }

    #[test]
    fn rejects_empty_combined_or_duplicate_rules_and_non_command_actions() {
        for rule in [
            "",
            "all = false",
            r#"kinds = ["video", "video"]"#,
            r#"all = true, kinds = ["image"]"#,
        ] {
            let source = format!("{MAIN}{}", menu("bad", "Bad", rule));
            assert!(matches!(
                ValidatedConfig::parse(&source),
                Err(ConfigError::InvalidFileSelection { .. })
            ));
        }
        let file_menu = menu("images", "Images", r#"kinds = ["image"]"#).replace(
            "type = \"exec\", argv = [\"true\"]",
            "type = \"open\", target = \"/tmp\"",
        );
        assert!(matches!(
            ValidatedConfig::parse(&format!("{MAIN}{file_menu}")),
            Err(ConfigError::InvalidFileMenuAction { .. })
        ));
    }
}
