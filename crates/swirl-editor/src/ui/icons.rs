//! Background icon discovery and thumbnail decoding for the chooser.
use super::{EditorApp, Icon, Selection, lucide};
use egui::{Align, Align2, Color32, FontId, RichText, Stroke, Vec2};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    path::{Path, PathBuf},
    sync::mpsc,
};
use swirl_daemon::{
    config::{RawConfig, ValidatedConfig},
    icon_catalog::{IconCatalog, PreparedIcon},
};

const MAX_CACHED_THUMBNAILS: usize = 256;
const MAX_PENDING_THUMBNAILS: usize = 36;
const TILE_HEIGHT: f32 = 60.0;

type ImageReply = (String, Option<egui::ColorImage>);

struct SystemIcon {
    path: Box<Path>,
    search_key: Box<str>,
}

impl SystemIcon {
    fn new(path: PathBuf) -> Self {
        // Fold the entire path once on the discovery thread. Keep the
        // original spelling for thumbnails and the saved icon reference.
        let search_key = path.to_string_lossy().to_lowercase().into_boxed_str();
        Self {
            path: path.into_boxed_path(),
            search_key,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Source {
    System,
    Lucide,
}
pub(super) struct IconPicker {
    send: mpsc::Sender<(String, egui::Context)>,
    receive: mpsc::Receiver<ImageReply>,
    recent: VecDeque<String>,
    images: HashMap<String, Option<egui::TextureHandle>>,
    pending: HashSet<String>,
    list: Option<mpsc::Receiver<Vec<SystemIcon>>>,
    system: Vec<SystemIcon>,
    target: Option<Selection>,
    query: String,
    filtered: Vec<usize>,
    dirty: bool,
    focus_search: bool,
    page: usize,
    source: Source,
}
fn thumbnail(reference: &str) -> Option<egui::ColorImage> {
    let path = Path::new(reference);
    let icon = if path.is_absolute() {
        PreparedIcon::from_file(path, 2).ok()?
    } else {
        let mut raw: RawConfig = toml::from_str(crate::document::NEW_CONFIG).ok()?;
        raw.menus[0].items.truncate(1);
        raw.menus[0].items[0].icon = Some(reference.into());
        let config = ValidatedConfig::parse(&toml::to_string(&raw).ok()?).ok()?;
        IconCatalog::prepare(&config).icon("browser", 2)?.clone()
    };
    Some(egui::ColorImage::new(
        [icon.width() as usize, icon.height() as usize],
        icon.pixels_bgra()
            .chunks_exact(4)
            .map(|p| egui::Color32::from_rgba_premultiplied(p[2], p[1], p[0], p[3]))
            .collect(),
    ))
}
impl Default for IconPicker {
    fn default() -> Self {
        let (send, requests) = mpsc::channel::<(String, egui::Context)>();
        let (results, receive) = mpsc::channel();
        std::thread::spawn(move || {
            while let Ok((reference, ctx)) = requests.recv() {
                let key = reference.clone();
                let image = thumbnail(&reference).or_else(|| {
                    let fallback = match reference.as_str() {
                        "folder" => "emoji:📁",
                        "web-browser" => "emoji:🌐",
                        "utilities-terminal" => "emoji:💻",
                        "preferences-system" => "emoji:⚙️",
                        _ => return None,
                    };
                    thumbnail(fallback)
                });
                if results.send((key, image)).is_err() {
                    break;
                }
                ctx.request_repaint();
            }
        });
        Self {
            send,
            receive,
            recent: VecDeque::new(),
            images: HashMap::new(),
            pending: HashSet::new(),
            list: None,
            system: vec![],
            target: None,
            query: String::new(),
            filtered: vec![],
            dirty: true,
            focus_search: false,
            page: 0,
            source: Source::System,
        }
    }
}
impl IconPicker {
    pub(super) fn is_open(&self) -> bool {
        self.target.is_some()
    }
    fn remember(&mut self, key: String, image: Option<egui::TextureHandle>) {
        if self.images.insert(key.clone(), image).is_some() {
            self.recent.retain(|old| old != &key);
        }
        self.recent.push_back(key);
        if self.recent.len() > MAX_CACHED_THUMBNAILS
            && let Some(oldest) = self.recent.pop_front()
        {
            self.images.remove(&oldest);
        }
    }

    fn collect_thumbnails(&mut self, ctx: &egui::Context) {
        while let Ok((key, image)) = self.receive.try_recv() {
            self.pending.remove(&key);
            self.remember(
                key.clone(),
                image.map(|image| ctx.load_texture(key, image, egui::TextureOptions::LINEAR)),
            );
        }
    }

    fn request(&mut self, ctx: &egui::Context, reference: &str) {
        if let Some(index) = self.recent.iter().position(|key| key == reference) {
            let key = self.recent.remove(index).unwrap();
            self.recent.push_back(key);
            return;
        }
        if self.pending.len() < MAX_PENDING_THUMBNAILS
            && self.pending.insert(reference.to_owned())
            && self.send.send((reference.into(), ctx.clone())).is_err()
        {
            self.pending.remove(reference);
            self.remember(reference.to_owned(), None);
        }
    }

    pub(super) fn button(&mut self, ui: &mut egui::Ui, reference: &str, label: &str) -> bool {
        self.collect_thumbnails(ui.ctx());
        self.request(ui.ctx(), reference);
        let response = if let Some(Some(texture)) = self.images.get(reference) {
            ui.add_sized(
                [48.0, 48.0],
                egui::Button::image(egui::Image::new((texture.id(), egui::vec2(32.0, 32.0)))),
            )
        } else {
            ui.add_sized([48.0, 48.0], Icon::Image.control(label))
        };
        response.on_hover_text(label).clicked()
    }
    pub(super) fn open(&mut self, target: Selection, ctx: &egui::Context, source: Source) {
        self.target = Some(target);
        self.query.clear();
        self.dirty = true;
        self.focus_search = true;
        self.show_source(source, ctx);
    }

    fn show_source(&mut self, source: Source, ctx: &egui::Context) {
        self.source = source;
        self.page = 0;
        if source == Source::System && self.system.is_empty() && self.list.is_none() {
            let (send, receive) = mpsc::channel();
            self.list = Some(receive);
            let ctx = ctx.clone();
            std::thread::spawn(move || {
                let icons = system_icons().into_iter().map(SystemIcon::new).collect();
                let _ = send.send(icons);
                ctx.request_repaint();
            });
        }
    }

    fn search(&mut self, ui: &mut egui::Ui) {
        let mut changed = false;
        let search = egui::Frame::new()
            .fill(ui.visuals().extreme_bg_color)
            .stroke(ui.visuals().widgets.inactive.bg_stroke)
            .corner_radius(6)
            .inner_margin(egui::Margin::symmetric(10, 0))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(Icon::Search.text().color(ovenling_ui::muted(ui)));
                    let row_height = ui.spacing().interact_size.y;
                    let clear_width = 28.0 + ui.spacing().item_spacing.x;
                    let input_width = ui.available_width() - clear_width;
                    let search = ui.add_sized(
                        [input_width, row_height],
                        egui::TextEdit::singleline(&mut self.query)
                            .id_salt("icon-search")
                            .frame(false)
                            .margin(egui::Margin::ZERO)
                            .vertical_align(Align::Center)
                            .hint_text("Search icons…")
                            .desired_width(f32::INFINITY),
                    );
                    changed = search.changed();
                    if ui
                        .add_enabled_ui(!self.query.is_empty(), |ui| {
                            ui.add_sized(
                                [28.0, row_height],
                                Icon::Close.control("Clear search").frame(false),
                            )
                        })
                        .inner
                        .clicked()
                    {
                        self.query.clear();
                        search.request_focus();
                        changed = true;
                    }
                    search
                })
                .inner
            })
            .inner;
        if std::mem::take(&mut self.focus_search) {
            search.request_focus();
        }
        if changed {
            self.dirty = true;
            self.page = 0;
        }
    }

    fn filter_system_icons(&mut self) {
        if !self.dirty {
            return;
        }
        let query = self.query.trim().to_lowercase();
        self.filtered.clear();
        if query.is_empty() {
            self.filtered.extend(0..self.system.len());
        } else {
            self.filtered.extend(
                self.system
                    .iter()
                    .enumerate()
                    .filter_map(|(index, icon)| icon.search_key.contains(&query).then_some(index)),
            );
        }
        self.dirty = false;
    }

    fn results(&mut self, ui: &mut egui::Ui, height: f32, current: Option<&str>) -> Option<String> {
        self.collect_thumbnails(ui.ctx());
        let lucide = if self.source == Source::Lucide {
            lucide_matches(&self.query)
        } else {
            self.filter_system_icons();
            Vec::new()
        };
        let count = if self.source == Source::Lucide {
            lucide.len()
        } else {
            self.filtered.len()
        };
        let width = ui.available_width();
        let spacing = ui.spacing().item_spacing;
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let columns = (width / 94.0).floor().clamp(1.0, 6.0) as usize;
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let rows = ((height + spacing.y) / (TILE_HEIGHT + spacing.y))
            .floor()
            .max(1.0) as usize;
        #[allow(clippy::cast_precision_loss)]
        let tile_width = (width + spacing.x) / columns as f32 - spacing.x;
        let page_size = columns * rows;
        let pages = count.div_ceil(page_size).max(1);
        self.page = self.page.min(pages - 1);
        let start = self.page * page_size;
        let end = (start + page_size).min(count);
        let searching_system = self.source == Source::System && self.list.is_some();

        let chosen = ui
            .allocate_ui_with_layout(
                Vec2::new(ui.available_width(), height),
                egui::Layout::top_down(Align::Min),
                |ui| {
                    ui.set_min_height(height);
                    if count == 0 {
                        ui.centered_and_justified(|ui| {
                            ui.vertical_centered(|ui| {
                                if searching_system {
                                    ovenling_ui::loading(ui, "Finding installed icons…");
                                } else if self.query.trim().is_empty() {
                                    ovenling_ui::empty(
                                        ui,
                                        "No installed icons found",
                                        "Try the bundled icons.",
                                        None,
                                    );
                                } else if ovenling_ui::empty(
                                    ui,
                                    "No icons match your search",
                                    "Try a different name.",
                                    Some("Clear search"),
                                ) {
                                    self.query.clear();
                                    self.page = 0;
                                    self.dirty = true;
                                    self.focus_search = true;
                                }
                            });
                        });
                        return None;
                    }
                    let mut selected = None;
                    for row in (start..end).step_by(columns) {
                        ui.horizontal(|ui| {
                            for index in row..(row + columns).min(end) {
                                let chosen = if let Some(&(name, glyph)) = lucide.get(index) {
                                    let reference = format!("lucide:{name}");
                                    icon_tile(
                                        ui,
                                        tile_width,
                                        name,
                                        &reference,
                                        current,
                                        Some(Artwork::Lucide(glyph)),
                                    )
                                    .then_some(reference)
                                } else {
                                    self.system_tile(ui, tile_width, index, current)
                                };
                                if chosen.is_some() {
                                    selected = chosen;
                                }
                            }
                        });
                    }
                    selected
                },
            )
            .inner;
        ui.separator();
        self.footer(ui, start, end, count, pages);
        chosen
    }

    fn system_tile(
        &mut self,
        ui: &mut egui::Ui,
        width: f32,
        index: usize,
        current: Option<&str>,
    ) -> Option<String> {
        let path = self.system[self.filtered[index]].path.clone();
        let reference = path.to_string_lossy();
        let name = path
            .file_stem()
            .map_or_else(|| reference.clone(), std::ffi::OsStr::to_string_lossy);
        self.request(ui.ctx(), &reference);
        let artwork = self
            .images
            .get(reference.as_ref())
            .and_then(|texture| texture.as_ref())
            .map(Artwork::Image);
        icon_tile(ui, width, &name, &reference, current, artwork).then(|| reference.into_owned())
    }

    fn footer(&mut self, ui: &mut egui::Ui, start: usize, end: usize, count: usize, pages: usize) {
        ui.horizontal(|ui| {
            let summary = match (count, pages) {
                (0, _) => return,
                (1, _) => "1 icon".into(),
                (_, 1) => format!("{count} icons"),
                _ => format!("{}–{end} of {count}", start + 1),
            };
            ui.label(
                RichText::new(summary)
                    .size(13.0)
                    .color(ovenling_ui::muted(ui)),
            );
            if pages == 1 {
                return;
            }
            ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                if ui
                    .add_enabled(self.page + 1 < pages, Icon::Expand.control("Next page"))
                    .clicked()
                {
                    self.page += 1;
                }
                if ui
                    .add_enabled(self.page > 0, Icon::Previous.control("Previous page"))
                    .clicked()
                {
                    self.page -= 1;
                }
                ui.label(
                    RichText::new(format!("Page {} of {pages}", self.page + 1))
                        .size(13.0)
                        .color(ovenling_ui::muted(ui)),
                );
            });
        });
    }
}

#[derive(Clone, Copy)]
enum Artwork<'a> {
    Lucide(char),
    Image(&'a egui::TextureHandle),
}

fn icon_tile(
    ui: &mut egui::Ui,
    width: f32,
    name: &str,
    reference: &str,
    current: Option<&str>,
    artwork: Option<Artwork<'_>>,
) -> bool {
    let selected = current == Some(reference);
    let (rect, response) =
        ui.allocate_exact_size(Vec2::new(width, TILE_HEIGHT), egui::Sense::click());
    response.widget_info(|| {
        egui::WidgetInfo::selected(egui::WidgetType::Button, ui.is_enabled(), selected, name)
    });
    if ui.is_rect_visible(rect) {
        let visuals = ui.style().interact(&response);
        let stroke = if selected || response.has_focus() {
            Stroke::new(1.0, ovenling_ui::surface(ui, ovenling_ui::ACCENT))
        } else if response.hovered() {
            visuals.bg_stroke
        } else {
            Stroke::NONE
        };
        let fill = if selected {
            ui.visuals().selection.bg_fill
        } else {
            visuals.weak_bg_fill
        };
        let painter = ui.painter();
        painter.rect(rect, 6.0, fill, stroke, egui::StrokeKind::Inside);
        let icon_center = egui::pos2(rect.center().x, rect.top() + 23.0);
        let foreground = ui.visuals().text_color();
        match artwork {
            Some(Artwork::Lucide(glyph)) => {
                painter.text(
                    icon_center,
                    Align2::CENTER_CENTER,
                    glyph.to_string(),
                    lucide::glyph_font(28.0),
                    foreground,
                );
            }
            Some(Artwork::Image(texture)) => {
                let source = texture.size_vec2();
                let size = source * (30.0 / source.x.max(source.y));
                painter.image(
                    texture.id(),
                    egui::Rect::from_center_size(icon_center, size),
                    egui::Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1.0, 1.0)),
                    Color32::WHITE,
                );
            }
            None => {
                painter.circle_filled(icon_center, 2.0, ovenling_ui::muted(ui));
            }
        }
        let name = egui::WidgetText::from(RichText::new(name).font(FontId::proportional(12.0)));
        let galley = name.into_galley(
            ui,
            Some(egui::TextWrapMode::Truncate),
            width - 14.0,
            egui::TextStyle::Small,
        );
        let position = egui::pos2(
            rect.center().x - galley.size().x / 2.0,
            rect.bottom() - galley.size().y - 7.0,
        );
        painter.galley(
            position,
            galley,
            if selected {
                foreground
            } else {
                ovenling_ui::muted(ui)
            },
        );
    }
    response.on_hover_text(reference).clicked()
}

fn lucide_matches(query: &str) -> Vec<(&'static str, char)> {
    let query = query.trim().to_ascii_lowercase();
    let query = query.strip_prefix("lucide:").unwrap_or(&query);
    swirl_daemon::lucide::icons()
        .filter(|(name, _)| name.contains(query))
        .collect()
}

#[cfg(windows)]
use swirl_daemon::desktop::system_icons;

#[cfg(unix)]
fn system_icons() -> Vec<PathBuf> {
    let mut roots = vec![];
    if let Some(home) = std::env::var_os("HOME") {
        let home = PathBuf::from(home);
        roots.push(home.join(".icons"));
        roots.push(
            std::env::var_os("XDG_DATA_HOME")
                .map_or_else(|| home.join(".local/share"), PathBuf::from)
                .join("icons"),
        );
    }
    let data =
        std::env::var_os("XDG_DATA_DIRS").unwrap_or_else(|| "/usr/local/share:/usr/share".into());
    for root in std::env::split_paths(&data) {
        roots.push(root.join("icons"));
        roots.push(root.join("pixmaps"));
    }
    discover_system_icons(roots)
}

#[cfg(any(unix, test))]
fn discover_system_icons(mut roots: Vec<PathBuf>) -> Vec<PathBuf> {
    use swirl_daemon::icon_catalog::is_icon_file_extension;

    let mut seen = HashSet::new();
    let mut paths = vec![];
    while let Some(root) = roots.pop() {
        let Ok(canonical) = root.canonicalize() else {
            continue;
        };
        if !seen.insert(canonical.clone()) {
            continue;
        }
        // Read through the resolved directory once, retaining the original
        // user-facing paths even when a theme is reached through symlinks.
        let Ok(entries) = canonical.read_dir() else {
            continue;
        };
        for entry in entries.flatten() {
            let path = root.join(entry.file_name());
            let directory = match entry.file_type() {
                Ok(kind) if !kind.is_symlink() => kind.is_dir(),
                _ => entry.path().is_dir(),
            };
            if directory {
                roots.push(path);
            } else if path
                .extension()
                .and_then(std::ffi::OsStr::to_str)
                .is_some_and(is_icon_file_extension)
            {
                paths.push(path);
            }
        }
    }
    paths.sort();
    paths.dedup();
    paths
}
impl EditorApp {
    pub(super) fn system_icon_picker(&mut self, ctx: &egui::Context) {
        let Some(target) = self.icon_picker.target.clone() else {
            return;
        };
        if let Some(receiver) = &self.icon_picker.list
            && let Ok(icons) = receiver.try_recv()
        {
            self.icon_picker.system = icons;
            self.icon_picker.dirty = true;
            self.icon_picker.list = None;
        }
        let current = target
            .item(&self.document.config.raw)
            .and_then(|item| item.icon.as_deref());
        let width = (ctx.content_rect().width() - 64.0).clamp(324.0, 620.0);
        let height = (ctx.content_rect().height() - 90.0).clamp(325.0, 580.0);
        let id = egui::Id::new("system-icon-picker");
        let dialog = egui::Modal::new(id)
            .area(
                egui::Modal::default_area(id)
                    .default_size(Vec2::new(width + 42.0, height + 42.0))
                    .fade_in(false),
            )
            .frame(
                egui::Frame::popup(&ctx.style())
                    .inner_margin(20)
                    .corner_radius(12),
            )
            .show(ctx, |ui| {
                ui.set_width(width);
                ui.set_height(height);
                ui.spacing_mut().item_spacing = egui::vec2(7.0, 9.0);
                ui.horizontal(|ui| {
                    ui.heading("Choose an icon");
                    ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                        if ui
                            .add(Icon::Close.control("Close icon picker").frame(false))
                            .clicked()
                        {
                            ui.close();
                        }
                    });
                });
                ui.horizontal(|ui| {
                    for (source, label) in
                        [(Source::Lucide, "Lucide"), (Source::System, "System icons")]
                    {
                        let selected = self.icon_picker.source == source;
                        if ui
                            .add_sized(
                                [112.0, 34.0],
                                egui::Button::new(label)
                                    .selected(selected)
                                    .frame_when_inactive(selected),
                            )
                            .clicked()
                            && !selected
                        {
                            self.icon_picker.show_source(source, ui.ctx());
                        }
                    }
                });
                self.icon_picker.search(ui);
                ui.separator();
                self.icon_picker
                    .results(ui, (ui.available_height() - 64.0).max(100.0), current)
            });
        if let Some(icon) = dialog.inner {
            self.queue_set(target.path().field("icon"), &icon);
            self.icon_picker.target = None;
        } else if dialog.should_close() {
            self.icon_picker.target = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thumbnail_cache_keeps_recently_used_entries_and_bounds_failures() {
        let mut picker = IconPicker::default();
        for i in 0..MAX_CACHED_THUMBNAILS {
            picker.remember(i.to_string(), None);
        }
        picker.request(&egui::Context::default(), "0");
        picker.remember("new".into(), None);
        assert!(picker.images.contains_key("0"));
        assert!(!picker.images.contains_key("1"));
        assert_eq!(picker.images.len(), MAX_CACHED_THUMBNAILS);
    }

    #[test]
    fn lucide_search_accepts_names_and_pasted_references_case_insensitively() {
        let names = |query| {
            lucide_matches(query)
                .into_iter()
                .map(|(name, _)| name)
                .collect::<Vec<_>>()
        };
        assert_eq!(names("  LuCiDe:ZoOm  "), ["zoom-in", "zoom-out"]);
        assert_eq!(names("rocket"), ["rocket"]);
        assert!(names("no-such-icon").is_empty());
        assert_eq!(
            lucide_matches("").len(),
            swirl_daemon::lucide::icons().len()
        );
    }

    #[test]
    fn system_search_matches_original_paths_across_query_changes() {
        let paths = [
            "Dark/Apps/Éditeur.SVG",
            "Dark/Places/Folder.png",
            "Light/Apps/Folder-Open.svg",
        ];
        let mut picker = IconPicker {
            system: paths
                .iter()
                .map(|path| SystemIcon::new(path.into()))
                .collect(),
            ..IconPicker::default()
        };
        for query in ["  ÉdiTeur ", "Apps/", "FOLDER", "DARK/P", "absent", ""] {
            picker.query = query.into();
            picker.dirty = true;
            picker.filter_system_icons();
            let actual = picker
                .filtered
                .iter()
                .map(|&i| picker.system[i].path.to_str().unwrap())
                .collect::<Vec<_>>();
            let expected = paths
                .into_iter()
                .filter(|path| path.to_lowercase().contains(&query.trim().to_lowercase()))
                .collect::<Vec<_>>();
            assert_eq!(actual, expected);
        }
    }

    #[test]
    #[cfg(unix)]
    fn discovery_follows_theme_links_once_and_keeps_the_original_path() {
        use std::os::unix::fs::symlink;
        let root = std::env::temp_dir().join(format!("swirl-picker-{}", uuid::Uuid::new_v4()));
        let theme = root.join("theme");
        let alias = root.join("alias");
        std::fs::create_dir_all(&theme).unwrap();
        std::fs::write(theme.join("Folder.png"), []).unwrap();
        symlink(&theme, &alias).unwrap();
        symlink(&theme, theme.join("cycle")).unwrap();
        symlink("Folder.png", theme.join("link.png")).unwrap();
        let found = discover_system_icons(vec![theme, alias.clone()]);
        std::fs::remove_dir_all(&root).unwrap();
        assert_eq!(found, [alias.join("Folder.png"), alias.join("link.png")]);
    }

    #[test]
    fn discovers_supported_system_icon_extensions_case_insensitively() {
        let root = std::env::temp_dir().join(format!("swirl-picker-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        let supported = [
            "cover.JPG",
            "logo.svg",
            "photo.jpeg",
            "sample.WeBp",
            "tile.png",
            "wallpaper.JXL",
        ];
        for file in supported.into_iter().chain(["unsupported.gif"]) {
            std::fs::write(root.join(file), []).unwrap();
        }

        let discovered = discover_system_icons(vec![root.clone()]);
        std::fs::remove_dir_all(&root).unwrap();

        assert_eq!(discovered, supported.map(|name| root.join(name)));
    }
}
