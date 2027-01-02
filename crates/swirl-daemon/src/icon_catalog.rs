//! Bounded, immutable icon preprocessing for swirl snapshots.
//!
//! Resolution and decoding happen while a catalog is prepared. Rendering only
//! performs stable-ID and integer-scale lookups and therefore never touches the
//! filesystem, parses desktop entries, or decodes images on the gesture path.

use std::collections::{HashMap, HashSet};
use std::env;
use std::error::Error;
use std::fmt;
use std::fs::{self, File};
use std::io::{Cursor, Read};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

#[cfg(unix)]
use freedesktop_desktop_entry::DesktopEntry;
use png::{ColorType, Decoder, Limits, Transformations};
use resvg::{tiny_skia, usvg};
#[cfg(unix)]
use rustix::fs::{FileType, Mode, OFlags, fstat, open};
use swirl_core::menu::{Menu, MenuItem, validate_icon_reference};

use crate::config::ValidatedConfig;

mod raster;

const MAX_ICON_THEME_BYTES: usize = 128;

/// Logical width and height reserved for every menu icon.
pub const ICON_LOGICAL_SIZE_PX: u32 = 20;

/// Smallest integer output scale preloaded into a catalog.
pub const MIN_ICON_SCALE: i32 = 1;

/// Largest integer output scale preloaded into a catalog.
pub const MAX_ICON_SCALE: i32 = 4;

/// Maximum number of distinct icon references resolved per configuration.
pub const MAX_UNIQUE_ICON_SPECS: usize = 256;

/// Maximum encoded size accepted for an icon or desktop file.
pub const MAX_ENCODED_ICON_BYTES: usize = 1024 * 1024;

/// Maximum width or height accepted from a decoded source image.
pub const MAX_SOURCE_DIMENSION_PX: u32 = 2048;

/// Maximum decoded source pixel count.
pub const MAX_SOURCE_PIXELS: u32 = 4_000_000;

/// Maximum decoded source allocation and retained catalog pixel data.
pub const MAX_ICON_PIXEL_BYTES: usize = 16 * 1024 * 1024;

const MAX_THEME_DIRECTORIES: usize = 512;
const MAX_THEME_INHERITANCE_DEPTH: usize = 8;
const MAX_THEME_INHERITED_NAMES: usize = 64;
const MAX_THEME_TRAVERSED_NAMES: usize = 128;
const MAX_ICON_SEARCH_ROOTS: usize = 64;
#[cfg(unix)]
const MAX_DESKTOP_SCAN_ENTRIES: usize = 4096;
#[cfg(unix)]
const MAX_DESKTOP_SCAN_DEPTH: usize = 16;

/// One immutable icon ready for direct composition into a SHM buffer.
///
/// Pixel rows are tightly packed, top to bottom. Each pixel is four bytes in
/// premultiplied BGRA8888 order.
#[derive(Clone, Eq, PartialEq)]
pub struct PreparedIcon {
    width: u32,
    height: u32,
    pixels_bgra: Arc<[u8]>,
}

impl PreparedIcon {
    /// Load one local icon at the requested scale for a file chooser thumbnail.
    ///
    /// # Errors
    /// Rejects invalid references, relative paths, unsupported scales and
    /// images that fail the normal catalog checks.
    pub fn from_file(path: &Path, scale: i32) -> Result<Self, IconFailureReason> {
        if !path.is_absolute()
            || !(MIN_ICON_SCALE..=MAX_ICON_SCALE).contains(&scale)
            || path
                .to_str()
                .is_none_or(|value| validate_icon_reference(value).is_err())
        {
            return Err(IconFailureReason::SourceUnavailable);
        }
        Self::from_source(&canonical_regular_file(path)?, scale)
    }

    fn from_source(source: &Path, scale: i32) -> Result<Self, IconFailureReason> {
        let mut icon = prepare_source(source, scale)?;
        icon.recolor_monochrome();
        Ok(icon)
    }

    fn recolor_monochrome(&mut self) {
        let mut base = None;
        for pixel in self
            .pixels_bgra
            .chunks_exact(4)
            .filter(|pixel| pixel[3] >= 32)
        {
            let rgb = [pixel[0], pixel[1], pixel[2]]
                .map(|channel| u16::from(channel) * 255 / u16::from(pixel[3]));
            // Recolor only neutral, single-tone artwork, not photographs or
            // intentionally colored application logos.
            if rgb.iter().max().unwrap() - rgb.iter().min().unwrap() > 8 {
                return;
            }
            if let Some(previous) = base
                && rgb[0].abs_diff(previous) > 8
            {
                return;
            }
            base = Some(rgb[0]);
        }
        if base.is_none() {
            return;
        }
        let mut pixels = self.pixels_bgra.to_vec();
        for pixel in pixels.chunks_exact_mut(4) {
            pixel[0] = pixel[3];
            pixel[1] = pixel[3];
            pixel[2] = pixel[3];
        }
        self.pixels_bgra = pixels.into();
    }

    /// Constructs a validated premultiplied BGRA image.
    ///
    /// This is crate-visible so presentation tests can inject deterministic
    /// images without invoking the filesystem-backed preprocessor.
    pub(crate) fn from_premultiplied_bgra(
        width: u32,
        height: u32,
        pixels_bgra: Vec<u8>,
    ) -> Option<Self> {
        let expected = pixel_bytes(width, height)?;
        if width == 0 || height == 0 || pixels_bgra.len() != expected {
            return None;
        }
        let valid_premultiplication = pixels_bgra.chunks_exact(4).all(|pixel| {
            let alpha = pixel[3];
            pixel[0] <= alpha && pixel[1] <= alpha && pixel[2] <= alpha
        });
        if !valid_premultiplication {
            return None;
        }
        Some(Self {
            width,
            height,
            pixels_bgra: pixels_bgra.into(),
        })
    }

    /// Physical pixel width.
    #[must_use]
    pub const fn width(&self) -> u32 {
        self.width
    }

    /// Physical pixel height.
    #[must_use]
    pub const fn height(&self) -> u32 {
        self.height
    }

    /// Tightly packed premultiplied BGRA8888 pixels.
    #[must_use]
    pub fn pixels_bgra(&self) -> &[u8] {
        &self.pixels_bgra
    }
}

impl fmt::Debug for PreparedIcon {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PreparedIcon")
            .field("width", &self.width)
            .field("height", &self.height)
            .field("pixel_bytes", &self.pixels_bgra.len())
            .finish()
    }
}

/// Aggregate preprocessing counts safe to include in diagnostics.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct IconCatalogStats {
    /// Number of configured menu items inspected.
    pub item_count: usize,
    /// Number of items that requested an explicit or desktop-entry icon.
    pub requested_item_count: usize,
    /// Number of distinct references admitted under the spec limit.
    pub unique_spec_count: usize,
    /// Number of distinct canonical files successfully resolved.
    pub resolved_source_count: usize,
    /// Number of successful item-and-scale entries.
    pub prepared_entry_count: usize,
    /// Number of item-and-scale entries that use the procedural fallback.
    pub fallback_entry_count: usize,
    /// Number of distinct references rejected by the spec limit.
    pub rejected_spec_count: usize,
    /// Number of requested item-and-scale entries affected by resolution or
    /// decoding failure.
    pub failed_attempt_count: usize,
    /// Total retained premultiplied pixel bytes.
    pub cached_pixel_bytes: usize,
}

/// A content-free reason suitable for logs and aggregate diagnostics.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum IconFailureReason {
    /// The configuration exceeded the unique-reference limit.
    TooManySpecifications,
    /// No matching regular file could be resolved.
    SourceUnavailable,
    /// The encoded source exceeded the read limit.
    EncodedSourceTooLarge,
    /// The source format is not supported by this build.
    UnsupportedFormat,
    /// Image syntax or compressed data was malformed.
    MalformedImage,
    /// Decoded source dimensions exceeded a bound.
    SourceDimensionsTooLarge,
    /// The catalog-wide retained pixel budget was exhausted.
    PixelBudgetExceeded,
    /// Desktop-entry metadata was absent, oversized, or malformed.
    DesktopMetadataUnavailable,
}

impl fmt::Display for IconFailureReason {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let description = match self {
            Self::TooManySpecifications => "too many distinct icon specifications",
            Self::SourceUnavailable => "icon source is unavailable",
            Self::EncodedSourceTooLarge => "encoded icon source is too large",
            Self::UnsupportedFormat => "icon source format is unsupported",
            Self::MalformedImage => "icon image is malformed",
            Self::SourceDimensionsTooLarge => "icon source dimensions are too large",
            Self::PixelBudgetExceeded => "icon pixel budget is exhausted",
            Self::DesktopMetadataUnavailable => "desktop icon metadata is unavailable",
        };
        formatter.write_str(description)
    }
}

impl Error for IconFailureReason {}

/// Immutable prepared icons keyed by globally stable item ID and exact scale.
#[derive(Default)]
pub struct IconCatalog {
    icons: HashMap<String, [Option<Arc<PreparedIcon>>; 4]>,
    stats: IconCatalogStats,
}

impl IconCatalog {
    /// Resolves and decodes all configured icons for integer scales 1 through 4.
    ///
    /// Any individual failure is converted to an absent entry so the renderer
    /// can use its built-in procedural fallback. The returned catalog is a
    /// complete theme-generation boundary: later filesystem changes cannot
    /// affect it.
    #[must_use]
    pub fn prepare(config: &ValidatedConfig) -> Self {
        let user_data_home = user_data_home();
        let desktop_roots = desktop_data_roots(user_data_home.as_deref());
        let legacy_icon_root = legacy_icon_root();
        let icon_roots = IconSearchRoots::from_data_roots(
            &desktop_roots,
            user_data_home.as_deref(),
            legacy_icon_root.as_deref(),
        );
        Self::prepare_with_search_roots(
            config,
            &desktop_roots,
            &icon_roots,
            #[cfg(unix)]
            crate::system_icon_theme::resolve,
            #[cfg(windows)]
            || "hicolor".to_owned(),
        )
    }

    /// Returns a prepared icon without performing any I/O or decoding.
    ///
    /// Only exact preloaded integer scales in `1..=4` are accepted.
    #[must_use]
    pub fn icon(&self, item_id: &str, scale: i32) -> Option<&PreparedIcon> {
        if !(MIN_ICON_SCALE..=MAX_ICON_SCALE).contains(&scale) {
            return None;
        }
        let index = usize::try_from(scale - MIN_ICON_SCALE).ok()?;
        self.icons.get(item_id)?.get(index)?.as_deref()
    }

    /// Returns content-free preprocessing statistics.
    #[must_use]
    pub const fn stats(&self) -> IconCatalogStats {
        self.stats
    }

    #[cfg(test)]
    pub(crate) fn for_test(
        entries: impl IntoIterator<Item = ((String, i32), PreparedIcon)>,
    ) -> Self {
        let mut icons = HashMap::<String, [Option<Arc<PreparedIcon>>; 4]>::new();
        let mut cached_pixel_bytes = 0;
        for ((item_id, scale), icon) in entries {
            let Ok(index) = usize::try_from(scale - MIN_ICON_SCALE) else {
                continue;
            };
            if index >= icon_scale_count() {
                continue;
            }
            cached_pixel_bytes += icon.pixels_bgra.len();
            icons
                .entry(item_id)
                .or_insert_with(|| std::array::from_fn(|_| None))[index] = Some(Arc::new(icon));
        }
        let prepared_entry_count = icons
            .values()
            .map(|scales| scales.iter().flatten().count())
            .sum();
        Self {
            stats: IconCatalogStats {
                prepared_entry_count,
                cached_pixel_bytes,
                ..IconCatalogStats::default()
            },
            icons,
        }
    }

    #[cfg(test)]
    fn prepare_with_roots(
        config: &ValidatedConfig,
        desktop_roots: &[PathBuf],
        user_data_home: Option<&Path>,
        theme: &str,
    ) -> Self {
        let icon_roots = IconSearchRoots::from_data_roots(desktop_roots, user_data_home, None);
        Self::prepare_with_search_roots(config, desktop_roots, &icon_roots, || theme.to_owned())
    }

    #[allow(clippy::too_many_lines)] // One bounded icon-generation pass and its caches.
    fn prepare_with_search_roots(
        config: &ValidatedConfig,
        desktop_roots: &[PathBuf],
        icon_roots: &IconSearchRoots,
        detect_theme: impl FnOnce() -> String,
    ) -> Self {
        let requests = icon_requests(config, desktop_roots);
        let system_theme = std::cell::LazyCell::new(detect_theme);

        let mut stats = IconCatalogStats {
            item_count: requests.len(),
            ..IconCatalogStats::default()
        };
        let mut rich_cache = HashMap::<String, [Option<Arc<PreparedIcon>>; 4]>::new();
        let rich_started = std::time::Instant::now();
        let mut admitted_specs = HashSet::<String>::new();
        let mut rejected_specs = HashSet::<String>::new();
        let mut source_cache = HashMap::<(String, i32), Result<PathBuf, IconFailureReason>>::new();
        let mut decoded_cache =
            HashMap::<(PathBuf, i32, u32), Result<Arc<PreparedIcon>, IconFailureReason>>::new();
        let mut resolved_sources = HashSet::<PathBuf>::new();
        let mut icons = HashMap::new();
        let mut cached_pixel_bytes = 0_usize;

        for request in requests {
            stats.requested_item_count += usize::from(request.requested);
            let Some(reference) = request.reference else {
                stats.fallback_entry_count = stats
                    .fallback_entry_count
                    .saturating_add(icon_scale_count());
                continue;
            };
            if !admitted_specs.contains(&reference) {
                if admitted_specs.len() >= MAX_UNIQUE_ICON_SPECS {
                    rejected_specs.insert(reference);
                    stats.fallback_entry_count = stats
                        .fallback_entry_count
                        .saturating_add(icon_scale_count());
                    continue;
                }
                admitted_specs.insert(reference.clone());
            }

            if crate::rich_icons::is_rich(&reference) {
                let scales = rich_cache.entry(reference.clone()).or_insert_with(|| {
                    prepare_rich_scales(&reference, &mut cached_pixel_bytes, rich_started)
                });
                let count = scales.iter().flatten().count();
                stats.prepared_entry_count += count;
                stats.fallback_entry_count += icon_scale_count() - count;
                stats.failed_attempt_count += icon_scale_count() - count;
                icons.insert(request.item_id.clone(), scales.clone());
                continue;
            }

            for (scale_index, scale) in (MIN_ICON_SCALE..=MAX_ICON_SCALE).enumerate() {
                let source_result = source_cache
                    .entry((reference.clone(), scale))
                    .or_insert_with(|| {
                        resolve_icon_source(
                            &reference,
                            if Path::new(&reference).is_absolute() {
                                "hicolor"
                            } else {
                                system_theme.as_str()
                            },
                            scale,
                            icon_roots,
                        )
                    });
                let Ok(source) = source_result else {
                    // Scale only changes the search order. A miss exhausted
                    // every directory, inherited theme and pixmap fallback.
                    // A decode failure below can still be specific to a size.
                    let remaining = icon_scale_count() - scale_index;
                    stats.failed_attempt_count =
                        stats.failed_attempt_count.saturating_add(remaining);
                    stats.fallback_entry_count =
                        stats.fallback_entry_count.saturating_add(remaining);
                    break;
                };
                resolved_sources.insert(source.clone());

                let cache_key = (source.clone(), scale, ICON_LOGICAL_SIZE_PX);
                let icon_result = decoded_cache.entry(cache_key).or_insert_with(|| {
                    let prepared = PreparedIcon::from_source(source, scale)?;
                    let bytes = prepared.pixels_bgra.len();
                    let next_total = cached_pixel_bytes
                        .checked_add(bytes)
                        .ok_or(IconFailureReason::PixelBudgetExceeded)?;
                    if next_total > MAX_ICON_PIXEL_BYTES {
                        return Err(IconFailureReason::PixelBudgetExceeded);
                    }
                    cached_pixel_bytes = next_total;
                    Ok(Arc::new(prepared))
                });

                if let Ok(icon) = icon_result {
                    icons
                        .entry(request.item_id.clone())
                        .or_insert_with(|| std::array::from_fn(|_| None))[scale_index] =
                        Some(Arc::clone(icon));
                    stats.prepared_entry_count = stats.prepared_entry_count.saturating_add(1);
                } else {
                    stats.failed_attempt_count = stats.failed_attempt_count.saturating_add(1);
                    stats.fallback_entry_count = stats.fallback_entry_count.saturating_add(1);
                }
            }
        }

        stats.unique_spec_count = admitted_specs.len();
        stats.rejected_spec_count = rejected_specs.len();
        stats.resolved_source_count = resolved_sources.len()
            + rich_cache
                .values()
                .filter(|scales| scales.iter().any(Option::is_some))
                .count();
        stats.cached_pixel_bytes = cached_pixel_bytes;
        Self { icons, stats }
    }
}

fn icon_requests(config: &ValidatedConfig, desktop_roots: &[PathBuf]) -> Vec<ItemRequest> {
    let mut requests = Vec::new();
    let mut desktop_icon_cache = HashMap::<String, Option<String>>::new();
    for menu_id in config.menu_ids() {
        let Some(snapshot) = config.menu(menu_id) else {
            continue;
        };
        collect_requests(
            &snapshot.menu,
            desktop_roots,
            &mut desktop_icon_cache,
            &mut requests,
        );
    }

    requests
}

fn prepare_rich_scales(
    reference: &str,
    cached_pixel_bytes: &mut usize,
    rich_started: std::time::Instant,
) -> [Option<Arc<PreparedIcon>>; 4] {
    let emoji = reference.strip_prefix("emoji:");
    // Load only the requested SVG and parse it once for all four display scales.
    let artwork = emoji
        .and_then(crate::twemoji::svg)
        .and_then(|source| parse_svg(&source).ok());
    let lucide = reference.strip_prefix("lucide:");
    let bytes = if emoji.is_some() || lucide.is_some() {
        None
    } else {
        Some(crate::rich_icons::bytes(
            reference,
            rich_started.elapsed() < std::time::Duration::from_secs(4),
        ))
    };
    std::array::from_fn(|index| {
        let scale = i32::try_from(index).ok()? + MIN_ICON_SCALE;
        let mut icon = if emoji.is_some() {
            render_svg(artwork.as_ref()?, scale).ok()?
        } else if let Some(name) = lucide {
            crate::rich_icons::lucide(name, scale).ok()?
        } else {
            prepare_bytes(
                Path::new("embedded.svg"),
                bytes.as_ref()?.as_ref().ok()?,
                scale,
            )
            .ok()?
        };
        if emoji.is_none() {
            icon.recolor_monochrome();
        }
        let next = cached_pixel_bytes.checked_add(icon.pixels_bgra.len())?;
        if next > MAX_ICON_PIXEL_BYTES {
            return None;
        }
        *cached_pixel_bytes = next;
        Some(Arc::new(icon))
    })
}

impl fmt::Debug for IconCatalog {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("IconCatalog")
            .field("stats", &self.stats)
            .finish_non_exhaustive()
    }
}

struct ItemRequest {
    item_id: String,
    requested: bool,
    reference: Option<String>,
}

fn collect_requests(
    menu: &Menu,
    desktop_roots: &[PathBuf],
    desktop_icon_cache: &mut HashMap<String, Option<String>>,
    requests: &mut Vec<ItemRequest>,
) {
    for item in menu.items.iter().chain(menu.centers.values()) {
        collect_item_requests(item, desktop_roots, desktop_icon_cache, requests);
    }
}

fn collect_item_requests(
    item: &MenuItem,
    desktop_roots: &[PathBuf],
    desktop_icon_cache: &mut HashMap<String, Option<String>>,
    requests: &mut Vec<ItemRequest>,
) {
    let requested = item.icon().is_some()
        || item
            .action()
            .and_then(swirl_core::menu::Action::desktop_entry_id)
            .is_some();
    let reference = item.icon().map(str::to_owned).or_else(|| {
        let desktop_id = item.action()?.desktop_entry_id()?;
        desktop_icon_cache
            .entry(desktop_id.to_owned())
            .or_insert_with(|| desktop_icon_reference(desktop_id, desktop_roots).ok())
            .clone()
    });
    requests.push(ItemRequest {
        item_id: item.id().to_owned(),
        requested,
        reference,
    });
    if let Some(children) = item.children() {
        for child in children {
            collect_item_requests(child, desktop_roots, desktop_icon_cache, requests);
        }
    }
}

#[cfg(windows)]
fn desktop_icon_reference(id: &str, _: &[PathBuf]) -> Result<String, IconFailureReason> {
    let error = IconFailureReason::DesktopMetadataUnavailable;
    let path = crate::desktop::application_path(id).ok_or(error)?;
    let reference = path.to_str().ok_or(error)?;
    validate_icon_reference(reference).map_err(|_| error)?;
    Ok(reference.to_owned())
}

#[cfg(unix)]
fn desktop_icon_reference(
    desktop_id: &str,
    data_roots: &[PathBuf],
) -> Result<String, IconFailureReason> {
    for root in data_roots {
        if !root.is_absolute() {
            continue;
        }
        let Some(desktop_path) = find_desktop_file(root, desktop_id) else {
            continue;
        };
        // The first exact desktop-file ID in XDG root order wins. If its
        // metadata is malformed or lacks Icon, lower-priority duplicates must
        // not silently replace it.
        let source = read_bounded_regular_file(&desktop_path)
            .map_err(|_| IconFailureReason::DesktopMetadataUnavailable)?;
        let text = std::str::from_utf8(&source)
            .map_err(|_| IconFailureReason::DesktopMetadataUnavailable)?;
        let entry = DesktopEntry::from_str(&desktop_path, text, None::<&[&str]>)
            .map_err(|_| IconFailureReason::DesktopMetadataUnavailable)?;
        let icon = entry
            .icon()
            .ok_or(IconFailureReason::DesktopMetadataUnavailable)?;
        validate_icon_reference(icon).map_err(|_| IconFailureReason::DesktopMetadataUnavailable)?;
        return Ok(icon.to_owned());
    }
    Err(IconFailureReason::DesktopMetadataUnavailable)
}

#[cfg(unix)]
fn find_desktop_file(data_root: &Path, desktop_id: &str) -> Option<PathBuf> {
    let applications = data_root.join("applications");
    let direct = applications.join(desktop_id);
    if fs::symlink_metadata(&direct).is_ok() {
        return Some(direct);
    }

    let mut pending = vec![(applications.clone(), 0_usize)];
    let mut inspected_entries = 0_usize;
    while let Some((directory, depth)) = pending.pop() {
        if depth >= MAX_DESKTOP_SCAN_DEPTH {
            continue;
        }
        let Ok(entries) = fs::read_dir(directory) else {
            continue;
        };
        for entry in entries.flatten() {
            inspected_entries = inspected_entries.saturating_add(1);
            if inspected_entries > MAX_DESKTOP_SCAN_ENTRIES {
                return None;
            }
            let path = entry.path();
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if file_type.is_dir() && !file_type.is_symlink() {
                pending.push((path, depth + 1));
                continue;
            }
            if desktop_id_for_path(&applications, &path).as_deref() == Some(desktop_id) {
                return Some(path);
            }
        }
    }
    None
}

#[cfg(unix)]
fn desktop_id_for_path(applications: &Path, path: &Path) -> Option<String> {
    let relative = path.strip_prefix(applications).ok()?;
    let mut parts = Vec::new();
    for component in relative.components() {
        let std::path::Component::Normal(component) = component else {
            return None;
        };
        parts.push(component.to_str()?);
    }
    let id = parts.join("-");
    id.ends_with(".desktop").then_some(id)
}

fn user_data_home() -> Option<PathBuf> {
    if let Some(data_home) = env::var_os("XDG_DATA_HOME") {
        let data_home = PathBuf::from(data_home);
        return data_home.is_absolute().then_some(data_home);
    }
    let home = PathBuf::from(env::var_os("HOME")?);
    home.is_absolute().then(|| home.join(".local/share"))
}

fn legacy_icon_root() -> Option<PathBuf> {
    let home = PathBuf::from(env::var_os("HOME")?);
    home.is_absolute().then(|| home.join(".icons"))
}

fn desktop_data_roots(user_data_home: Option<&Path>) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Some(data_home) = user_data_home {
        push_absolute_unique(&mut roots, data_home.to_owned());
    }

    if let Some(data_dirs) = env::var_os("XDG_DATA_DIRS") {
        for root in env::split_paths(&data_dirs) {
            push_absolute_unique(&mut roots, root);
        }
    } else {
        push_absolute_unique(&mut roots, PathBuf::from("/usr/local/share"));
        push_absolute_unique(&mut roots, PathBuf::from("/usr/share"));
    }
    roots
}

fn push_absolute_unique(roots: &mut Vec<PathBuf>, root: PathBuf) {
    if roots.len() < MAX_ICON_SEARCH_ROOTS && root.is_absolute() && !roots.contains(&root) {
        roots.push(root);
    }
}

#[derive(Debug, Default)]
struct IconSearchRoots {
    themes: Vec<PathBuf>,
    pixmaps: Vec<PathBuf>,
}

impl IconSearchRoots {
    fn from_data_roots(
        data_roots: &[PathBuf],
        user_data_home: Option<&Path>,
        legacy_icons: Option<&Path>,
    ) -> Self {
        let mut themes = Vec::new();
        let mut pixmaps = Vec::new();

        if let Some(data_home) = user_data_home.filter(|path| path.is_absolute()) {
            push_absolute_unique(&mut themes, data_home.join("icons"));
            push_absolute_unique(&mut pixmaps, data_home.join("pixmaps"));
        }
        if let Some(legacy_icons) = legacy_icons.filter(|path| path.is_absolute()) {
            push_absolute_unique(&mut themes, legacy_icons.to_owned());
        }
        for data_root in data_roots {
            if !data_root.is_absolute() {
                continue;
            }
            push_absolute_unique(&mut themes, data_root.join("icons"));
            push_absolute_unique(&mut pixmaps, data_root.join("pixmaps"));
        }
        #[cfg(unix)]
        let system_pixmaps = PathBuf::from("/usr/share/pixmaps");
        #[cfg(unix)]
        if !pixmaps.contains(&system_pixmaps) {
            if pixmaps.len() >= MAX_ICON_SEARCH_ROOTS {
                pixmaps.pop();
            }
            pixmaps.push(system_pixmaps);
        }

        Self { themes, pixmaps }
    }
}

fn resolve_icon_source(
    reference: &str,
    icon_theme: &str,
    scale: i32,
    roots: &IconSearchRoots,
) -> Result<PathBuf, IconFailureReason> {
    let configured_path = Path::new(reference);
    if configured_path.is_absolute() {
        return canonical_regular_file(configured_path);
    }

    if !is_single_normal_component(reference)
        || !is_safe_theme_name(icon_theme)
        || !(MIN_ICON_SCALE..=MAX_ICON_SCALE).contains(&scale)
    {
        return Err(IconFailureReason::SourceUnavailable);
    }

    resolve_theme_icon(&roots.themes, icon_theme, reference, scale)
        .or_else(|| resolve_pixmap_icon(&roots.pixmaps, reference))
        .ok_or(IconFailureReason::SourceUnavailable)
}

fn resolve_theme_icon(
    roots: &[PathBuf],
    icon_theme: &str,
    reference: &str,
    scale: i32,
) -> Option<PathBuf> {
    if roots.is_empty()
        || !is_safe_theme_name(icon_theme)
        || !is_single_normal_component(reference)
        || !(MIN_ICON_SCALE..=MAX_ICON_SCALE).contains(&scale)
    {
        return None;
    }

    if icon_theme == "hicolor" {
        return resolve_direct_theme_icon(roots, "hicolor", reference, scale).0;
    }

    let mut traversal = ThemeTraversal::default();
    resolve_inherited_theme_icon(roots, icon_theme, reference, scale, &mut traversal, 0)
        .or_else(|| resolve_direct_theme_icon(roots, "hicolor", reference, scale).0)
}

#[derive(Default)]
struct ThemeTraversal {
    shallowest_depth: HashMap<String, usize>,
}

fn resolve_inherited_theme_icon(
    roots: &[PathBuf],
    icon_theme: &str,
    reference: &str,
    scale: i32,
    traversal: &mut ThemeTraversal,
    depth: usize,
) -> Option<PathBuf> {
    if depth >= MAX_THEME_INHERITANCE_DEPTH
        || icon_theme == "hicolor"
        || !is_safe_theme_name(icon_theme)
    {
        return None;
    }
    if traversal
        .shallowest_depth
        .get(icon_theme)
        .is_some_and(|known_depth| *known_depth <= depth)
    {
        return None;
    }
    if traversal.shallowest_depth.len() >= MAX_THEME_TRAVERSED_NAMES
        && !traversal.shallowest_depth.contains_key(icon_theme)
    {
        return None;
    }
    traversal
        .shallowest_depth
        .insert(icon_theme.to_owned(), depth);

    let (direct, inherits) = resolve_direct_theme_icon(roots, icon_theme, reference, scale);
    if direct.is_some() {
        return direct;
    }
    for inherited in inherits {
        if let Some(path) =
            resolve_inherited_theme_icon(roots, &inherited, reference, scale, traversal, depth + 1)
        {
            return Some(path);
        }
    }
    None
}

fn resolve_direct_theme_icon(
    roots: &[PathBuf],
    icon_theme: &str,
    reference: &str,
    scale: i32,
) -> (Option<PathBuf>, Vec<String>) {
    let Some(index) = load_theme_index(roots, icon_theme) else {
        return (None, Vec::new());
    };
    let UserThemeIndex {
        mut directories,
        inherits,
    } = index;
    let Some(target_physical) = u32::try_from(scale)
        .ok()
        .and_then(|scale| scale.checked_mul(ICON_LOGICAL_SIZE_PX))
    else {
        return (None, inherits);
    };
    let requested_scale = u32::try_from(scale).unwrap_or(0);
    let filenames = icon_filenames(reference);

    // Rank directories before touching the filesystem. The stable sort keeps
    // index order for exact logical size/scale matches and physical-size ties.
    directories.sort_by_key(|directory| {
        if directory.matches_size(ICON_LOGICAL_SIZE_PX, requested_scale) {
            (false, 0)
        } else {
            (true, directory.distance(target_physical))
        }
    });
    let theme_roots: Vec<_> = roots
        .iter()
        .take(MAX_ICON_SEARCH_ROOTS)
        .map(|root| root.join(icon_theme))
        .filter(|root| root.is_dir())
        .map(|root| root.canonicalize().unwrap_or(root))
        .collect();
    for directory in directories {
        for root in &theme_roots {
            if let Some(path) = find_icon_file(&root.join(&directory.path), &filenames) {
                return (Some(path), inherits);
            }
        }
    }
    (None, inherits)
}

fn find_icon_file(directory: &Path, filenames: &[String]) -> Option<PathBuf> {
    if !directory.is_dir() {
        return None;
    }
    for filename in filenames {
        let path = directory.join(filename);
        // Canonicalizing every missing candidate repeatedly resolves all the
        // symlinks in the search path. Still validate and open every match.
        if path.is_file()
            && let Ok(source) = canonical_regular_file(&path)
        {
            return Some(source);
        }
    }
    None
}

fn load_theme_index(roots: &[PathBuf], icon_theme: &str) -> Option<UserThemeIndex> {
    if !is_safe_theme_name(icon_theme) {
        return None;
    }
    for root in roots.iter().take(MAX_ICON_SEARCH_ROOTS) {
        if let Some(mut index) = parse_user_theme_index(&root.join(icon_theme)) {
            index.inherits.retain(|inherited| inherited != "hicolor");
            return Some(index);
        }
    }
    None
}

fn resolve_pixmap_icon(roots: &[PathBuf], reference: &str) -> Option<PathBuf> {
    let filenames = icon_filenames(reference);
    roots
        .iter()
        .take(MAX_ICON_SEARCH_ROOTS)
        .find_map(|root| find_icon_file(root, &filenames))
}

fn is_single_normal_component(value: &str) -> bool {
    if value.is_empty() || value.contains(['/', '\\']) {
        return false;
    }
    let mut components = Path::new(value).components();
    matches!(components.next(), Some(Component::Normal(_))) && components.next().is_none()
}

pub(crate) fn is_safe_theme_name(value: &str) -> bool {
    is_single_normal_component(value)
        && value.len() <= MAX_ICON_THEME_BYTES
        && value.trim() == value
        && value.is_ascii()
        && !value.contains([',', ' '])
        && !value.chars().any(char::is_control)
}

const ICON_FILE_EXTENSIONS: &[&str] = &["png", "svg", "jpg", "jpeg", "webp", "jxl"];

/// Whether the extension (without the dot) identifies a supported icon file.
#[must_use]
pub fn is_icon_file_extension(extension: &str) -> bool {
    ICON_FILE_EXTENSIONS
        .iter()
        .any(|supported| extension.eq_ignore_ascii_case(supported))
}

fn icon_filenames(reference: &str) -> Vec<String> {
    if Path::new(reference)
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(is_icon_file_extension)
    {
        vec![reference.to_owned()]
    } else {
        ICON_FILE_EXTENSIONS
            .iter()
            .map(|extension| format!("{reference}.{extension}"))
            .collect()
    }
}

struct UserThemeIndex {
    directories: Vec<UserThemeDirectory>,
    inherits: Vec<String>,
}

struct UserThemeDirectory {
    path: PathBuf,
    size: u32,
    scale: u32,
    minimum_size: u32,
    maximum_size: u32,
    threshold: u32,
    kind: ThemeDirectoryKind,
}

#[derive(Clone, Copy)]
enum ThemeDirectoryKind {
    Fixed,
    Scalable,
    Threshold,
}

impl UserThemeDirectory {
    fn matches_size(&self, target_size: u32, target_scale: u32) -> bool {
        if self.scale.max(1) != target_scale {
            return false;
        }
        match self.kind {
            ThemeDirectoryKind::Fixed => self.size == target_size,
            ThemeDirectoryKind::Scalable => {
                (self.minimum_size..=self.maximum_size).contains(&target_size)
            }
            ThemeDirectoryKind::Threshold => {
                let minimum = self.size.saturating_sub(self.threshold);
                let maximum = self.size.saturating_add(self.threshold);
                (minimum..=maximum).contains(&target_size)
            }
        }
    }

    fn distance(&self, target_physical: u32) -> u32 {
        let scale = self.scale.max(1);
        let (minimum, maximum) = match self.kind {
            ThemeDirectoryKind::Fixed => {
                let size = self.size.saturating_mul(scale);
                (size, size)
            }
            ThemeDirectoryKind::Scalable => (
                self.minimum_size.saturating_mul(scale),
                self.maximum_size.saturating_mul(scale),
            ),
            ThemeDirectoryKind::Threshold => {
                let minimum = self
                    .size
                    .saturating_sub(self.threshold)
                    .saturating_mul(scale);
                let maximum = self
                    .size
                    .saturating_add(self.threshold)
                    .saturating_mul(scale);
                (minimum, maximum)
            }
        };
        if target_physical < minimum {
            minimum - target_physical
        } else {
            target_physical.saturating_sub(maximum)
        }
    }
}

#[derive(Default)]
struct RawThemeDirectory {
    size: Option<u32>,
    scale: Option<u32>,
    minimum_size: Option<u32>,
    maximum_size: Option<u32>,
    threshold: Option<u32>,
    kind: Option<ThemeDirectoryKind>,
}

fn parse_user_theme_index(theme_root: &Path) -> Option<UserThemeIndex> {
    let bytes = read_bounded_regular_file(&theme_root.join("index.theme")).ok()?;
    let source = std::str::from_utf8(&bytes).ok()?;
    let mut current_section = "";
    let mut saw_icon_theme_section = false;
    let mut declared_directories = Vec::<String>::new();
    let mut inherits = Vec::<String>::new();
    let mut raw_directories = HashMap::<String, RawThemeDirectory>::new();

    for source_line in source.lines() {
        let line = source_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some(section) = line
            .strip_prefix('[')
            .and_then(|line| line.strip_suffix(']'))
        {
            current_section = section;
            saw_icon_theme_section |= section == "Icon Theme";
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        let value = value.trim();
        if current_section == "Icon Theme" {
            match key {
                "Directories" | "ScaledDirectories" => {
                    for directory in value.split(',').map(str::trim) {
                        if declared_directories.len() >= MAX_THEME_DIRECTORIES {
                            break;
                        }
                        if is_safe_theme_directory(directory)
                            && !declared_directories.iter().any(|known| known == directory)
                        {
                            declared_directories.push(directory.to_owned());
                        }
                    }
                }
                "Inherits" => {
                    for inherited in value.split(',').map(str::trim) {
                        if inherits.len() >= MAX_THEME_INHERITED_NAMES
                            || !is_safe_theme_name(inherited)
                        {
                            continue;
                        }
                        if !inherits.iter().any(|known| known == inherited) {
                            inherits.push(inherited.to_owned());
                        }
                    }
                }
                _ => {}
            }
            continue;
        }
        if !declared_directories
            .iter()
            .any(|directory| directory == current_section)
        {
            continue;
        }
        let directory = raw_directories
            .entry(current_section.to_owned())
            .or_default();
        match key {
            "Size" => directory.size = value.parse().ok(),
            "Scale" => directory.scale = value.parse().ok(),
            "MinSize" => directory.minimum_size = value.parse().ok(),
            "MaxSize" => directory.maximum_size = value.parse().ok(),
            "Threshold" => directory.threshold = value.parse().ok(),
            "Type" => {
                directory.kind = match value {
                    "Fixed" => Some(ThemeDirectoryKind::Fixed),
                    "Scalable" => Some(ThemeDirectoryKind::Scalable),
                    "Threshold" => Some(ThemeDirectoryKind::Threshold),
                    _ => None,
                };
            }
            _ => {}
        }
    }

    if !saw_icon_theme_section {
        return None;
    }
    let directories = build_user_theme_directories(declared_directories, &mut raw_directories);
    if directories.is_empty() {
        return None;
    }
    Some(UserThemeIndex {
        directories,
        inherits,
    })
}

fn build_user_theme_directories(
    declared_directories: Vec<String>,
    raw_directories: &mut HashMap<String, RawThemeDirectory>,
) -> Vec<UserThemeDirectory> {
    declared_directories
        .into_iter()
        .filter_map(|path| {
            let raw = raw_directories.remove(&path)?;
            let size = raw.size?;
            let kind = raw.kind.unwrap_or(ThemeDirectoryKind::Threshold);
            Some(UserThemeDirectory {
                path: PathBuf::from(path),
                size,
                scale: raw.scale.unwrap_or(1).max(1),
                minimum_size: raw.minimum_size.unwrap_or(size),
                maximum_size: raw.maximum_size.unwrap_or(size),
                threshold: raw.threshold.unwrap_or(2),
                kind,
            })
        })
        .collect()
}

fn is_safe_theme_directory(directory: &str) -> bool {
    !directory.is_empty()
        && Path::new(directory)
            .components()
            .all(|component| matches!(component, std::path::Component::Normal(_)))
}

fn canonical_regular_file(path: &Path) -> Result<PathBuf, IconFailureReason> {
    let canonical = fs::canonicalize(path).map_err(|_| IconFailureReason::SourceUnavailable)?;
    let file = open_regular_file(&canonical)?;
    drop(file);
    Ok(canonical)
}

pub(crate) fn read_bounded_regular_file(path: &Path) -> Result<Vec<u8>, IconFailureReason> {
    let canonical = fs::canonicalize(path).map_err(|_| IconFailureReason::SourceUnavailable)?;
    let file = open_regular_file(&canonical)?;
    let file_size = file
        .metadata()
        .map_err(|_| IconFailureReason::SourceUnavailable)?
        .len();
    if file_size > u64::try_from(MAX_ENCODED_ICON_BYTES).unwrap_or(u64::MAX) {
        return Err(IconFailureReason::EncodedSourceTooLarge);
    }

    let read_limit = u64::try_from(MAX_ENCODED_ICON_BYTES)
        .unwrap_or(u64::MAX)
        .saturating_add(1);
    let mut bytes = Vec::new();
    file.take(read_limit)
        .read_to_end(&mut bytes)
        .map_err(|_| IconFailureReason::SourceUnavailable)?;
    if bytes.len() > MAX_ENCODED_ICON_BYTES {
        return Err(IconFailureReason::EncodedSourceTooLarge);
    }
    Ok(bytes)
}

#[cfg(unix)]
fn open_regular_file(path: &Path) -> Result<File, IconFailureReason> {
    let file = open(
        path,
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
        Mode::empty(),
    )
    .map_err(|_| IconFailureReason::SourceUnavailable)?;
    let stat = fstat(&file).map_err(|_| IconFailureReason::SourceUnavailable)?;
    if !FileType::from_raw_mode(stat.st_mode).is_file() {
        return Err(IconFailureReason::SourceUnavailable);
    }
    Ok(File::from(file))
}

#[cfg(windows)]
fn open_regular_file(path: &Path) -> Result<File, IconFailureReason> {
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
    let error = IconFailureReason::SourceUnavailable;
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(0x0020_0000) // FILE_FLAG_OPEN_REPARSE_POINT
        .open(path)
        .map_err(|_| error)?;
    let meta = file.metadata().map_err(|_| error)?;
    if !meta.is_file() || meta.file_attributes() & 0x400 != 0 {
        return Err(error);
    }
    Ok(file)
}

fn prepare_source(path: &Path, scale: i32) -> Result<PreparedIcon, IconFailureReason> {
    #[cfg(windows)]
    if path
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("exe") || ext.eq_ignore_ascii_case("lnk"))
    {
        let side = target_size(scale)?;
        let pixels = swirl_windows::actions::application_icon(path, side)
            .ok_or(IconFailureReason::SourceUnavailable)?;
        return PreparedIcon::from_premultiplied_bgra(side, side, pixels)
            .ok_or(IconFailureReason::MalformedImage);
    }
    let bytes = read_bounded_regular_file(path)?;
    prepare_bytes(path, &bytes, scale)
}

fn prepare_bytes(path: &Path, bytes: &[u8], scale: i32) -> Result<PreparedIcon, IconFailureReason> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return prepare_png(bytes, scale);
    }
    if let Some(format) = raster::RasterFormat::detect(bytes) {
        return format.prepare(bytes, scale);
    }
    if is_svg_source(path, bytes) {
        return prepare_svg(bytes, scale);
    }
    Err(IconFailureReason::UnsupportedFormat)
}

fn is_svg_source(path: &Path, bytes: &[u8]) -> bool {
    let has_svg_extension = path
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| extension.eq_ignore_ascii_case("svg"));
    has_svg_extension
        || bytes
            .iter()
            .copied()
            .skip_while(u8::is_ascii_whitespace)
            .take(5)
            .eq(b"<svg".iter().copied())
        || bytes
            .iter()
            .copied()
            .skip_while(u8::is_ascii_whitespace)
            .take(5)
            .eq(b"<?xml".iter().copied())
}

fn prepare_svg(bytes: &[u8], scale: i32) -> Result<PreparedIcon, IconFailureReason> {
    render_svg(&parse_svg(bytes)?, scale)
}

fn parse_svg(bytes: &[u8]) -> Result<usvg::Tree, IconFailureReason> {
    let options = usvg::Options {
        resources_dir: None,
        image_href_resolver: usvg::ImageHrefResolver {
            resolve_data: Box::new(|_, _, _| None),
            resolve_string: Box::new(|_, _| None),
        },
        ..usvg::Options::default()
    };
    let tree =
        usvg::Tree::from_data(bytes, &options).map_err(|_| IconFailureReason::MalformedImage)?;
    validate_source_dimensions(
        f64::from(tree.size().width()),
        f64::from(tree.size().height()),
    )?;
    Ok(tree)
}

fn render_svg(tree: &usvg::Tree, scale: i32) -> Result<PreparedIcon, IconFailureReason> {
    let target = target_size(scale)?;
    let target_f32 =
        f32::from(u16::try_from(target).map_err(|_| IconFailureReason::SourceDimensionsTooLarge)?);
    let source_width_f32 = tree.size().width();
    let source_height_f32 = tree.size().height();
    let fit_scale = (target_f32 / source_width_f32).min(target_f32 / source_height_f32);
    let offset_x = (target_f32 - source_width_f32 * fit_scale) / 2.0;
    let offset_y = (target_f32 - source_height_f32 * fit_scale) / 2.0;
    let transform =
        tiny_skia::Transform::from_row(fit_scale, 0.0, 0.0, fit_scale, offset_x, offset_y);
    let mut pixmap =
        tiny_skia::Pixmap::new(target, target).ok_or(IconFailureReason::PixelBudgetExceeded)?;
    resvg::render(tree, transform, &mut pixmap.as_mut());
    prepared_from_premultiplied_rgba(target, target, pixmap.data())
}

fn prepare_png(bytes: &[u8], scale: i32) -> Result<PreparedIcon, IconFailureReason> {
    let cursor = Cursor::new(bytes);
    let mut decoder = Decoder::new_with_limits(
        cursor,
        Limits {
            bytes: MAX_ICON_PIXEL_BYTES,
        },
    );
    decoder.set_ignore_text_chunk(true);
    decoder.set_ignore_iccp_chunk(true);
    decoder.set_transformations(Transformations::normalize_to_color8());
    let mut reader = decoder
        .read_info()
        .map_err(|_| IconFailureReason::MalformedImage)?;
    let source_width = reader.info().width;
    let source_height = reader.info().height;
    validate_source_dimensions(f64::from(source_width), f64::from(source_height))?;
    let decoded_bytes = reader
        .output_buffer_size()
        .ok_or(IconFailureReason::SourceDimensionsTooLarge)?;
    if decoded_bytes > MAX_ICON_PIXEL_BYTES {
        return Err(IconFailureReason::SourceDimensionsTooLarge);
    }
    let mut pixel_buffer = vec![0_u8; decoded_bytes];
    let output = reader
        .next_frame(&mut pixel_buffer)
        .map_err(|_| IconFailureReason::MalformedImage)?;
    pixel_buffer.truncate(output.buffer_size());
    let premultiplied_rgba =
        samples_to_premultiplied_rgba(&pixel_buffer, output.color_type, false)?;
    resize_premultiplied_rgba(
        &premultiplied_rgba,
        output.width,
        output.height,
        target_size(scale)?,
    )
}

fn samples_to_premultiplied_rgba(
    decoded: &[u8],
    color_type: ColorType,
    associated_alpha: bool,
) -> Result<Vec<u8>, IconFailureReason> {
    let samples = color_type.samples();
    if samples == 0 || !decoded.len().is_multiple_of(samples) {
        return Err(IconFailureReason::MalformedImage);
    }
    let pixel_count = decoded.len() / samples;
    let output_len = pixel_count
        .checked_mul(4)
        .ok_or(IconFailureReason::SourceDimensionsTooLarge)?;
    if output_len > MAX_ICON_PIXEL_BYTES {
        return Err(IconFailureReason::SourceDimensionsTooLarge);
    }
    let mut rgba = Vec::with_capacity(output_len);
    for pixel in decoded.chunks_exact(samples) {
        let (red, green, blue, alpha) = match color_type {
            ColorType::Grayscale => (pixel[0], pixel[0], pixel[0], u8::MAX),
            ColorType::Rgb => (pixel[0], pixel[1], pixel[2], u8::MAX),
            ColorType::GrayscaleAlpha => (pixel[0], pixel[0], pixel[0], pixel[1]),
            ColorType::Rgba => (pixel[0], pixel[1], pixel[2], pixel[3]),
            ColorType::Indexed => return Err(IconFailureReason::MalformedImage),
        };
        let premultiply = |channel: u8| {
            if associated_alpha {
                channel.min(alpha)
            } else {
                premultiply_channel(channel, alpha)
            }
        };
        rgba.extend_from_slice(&[
            premultiply(red),
            premultiply(green),
            premultiply(blue),
            alpha,
        ]);
    }
    Ok(rgba)
}

fn resize_premultiplied_rgba(
    source: &[u8],
    source_width: u32,
    source_height: u32,
    target: u32,
) -> Result<PreparedIcon, IconFailureReason> {
    let expected_source_bytes = pixel_bytes(source_width, source_height)
        .ok_or(IconFailureReason::SourceDimensionsTooLarge)?;
    if source.len() != expected_source_bytes {
        return Err(IconFailureReason::MalformedImage);
    }

    let (fitted_width, fitted_height) = fitted_dimensions(source_width, source_height, target);
    let offset_x = (target - fitted_width) / 2;
    let offset_y = (target - fitted_height) / 2;
    let mut output =
        vec![0_u8; pixel_bytes(target, target).ok_or(IconFailureReason::PixelBudgetExceeded)?];

    for destination_y in 0..fitted_height {
        let (y0, y_weight, y_denominator) =
            source_coordinate(destination_y, source_height, fitted_height);
        let y1 = y0.saturating_add(1).min(source_height.saturating_sub(1));
        for destination_x in 0..fitted_width {
            let (x0, x_weight, x_denominator) =
                source_coordinate(destination_x, source_width, fitted_width);
            let x1 = x0.saturating_add(1).min(source_width.saturating_sub(1));
            let mut rgba = [0_u8; 4];
            for (channel, output_channel) in rgba.iter_mut().enumerate() {
                let top = interpolate(
                    source_channel(source, source_width, x0, y0, channel),
                    source_channel(source, source_width, x1, y0, channel),
                    x_weight,
                    x_denominator,
                );
                let bottom = interpolate(
                    source_channel(source, source_width, x0, y1, channel),
                    source_channel(source, source_width, x1, y1, channel),
                    x_weight,
                    x_denominator,
                );
                *output_channel = interpolate(top, bottom, y_weight, y_denominator);
            }
            rgba[0] = rgba[0].min(rgba[3]);
            rgba[1] = rgba[1].min(rgba[3]);
            rgba[2] = rgba[2].min(rgba[3]);
            let destination_index = usize::try_from(
                ((offset_y + destination_y) * target + offset_x + destination_x) * 4,
            )
            .map_err(|_| IconFailureReason::PixelBudgetExceeded)?;
            output[destination_index..destination_index + 4]
                .copy_from_slice(&[rgba[2], rgba[1], rgba[0], rgba[3]]);
        }
    }

    PreparedIcon::from_premultiplied_bgra(target, target, output)
        .ok_or(IconFailureReason::MalformedImage)
}

fn fitted_dimensions(source_width: u32, source_height: u32, target: u32) -> (u32, u32) {
    if source_width >= source_height {
        let numerator = u64::from(source_height) * u64::from(target) + u64::from(source_width) / 2;
        let height = u32::try_from(numerator / u64::from(source_width))
            .unwrap_or(target)
            .clamp(1, target);
        (target, height)
    } else {
        let numerator = u64::from(source_width) * u64::from(target) + u64::from(source_height) / 2;
        let width = u32::try_from(numerator / u64::from(source_height))
            .unwrap_or(target)
            .clamp(1, target);
        (width, target)
    }
}

fn source_coordinate(destination: u32, source_size: u32, destination_size: u32) -> (u32, u64, u64) {
    let denominator = u64::from(destination_size) * 2;
    let centered_numerator = (u64::from(destination) * 2 + 1) * u64::from(source_size);
    let numerator = centered_numerator
        .saturating_sub(u64::from(destination_size))
        .min(u64::from(source_size.saturating_sub(1)) * denominator);
    let base = u32::try_from(numerator / denominator).unwrap_or(source_size.saturating_sub(1));
    (base, numerator % denominator, denominator)
}

fn source_channel(source: &[u8], source_width: u32, x: u32, y: u32, channel: usize) -> u8 {
    let index = usize::try_from((y * source_width + x) * 4).unwrap_or(0) + channel;
    source[index]
}

fn interpolate(first: u8, second: u8, weight: u64, denominator: u64) -> u8 {
    let weighted =
        u64::from(first) * (denominator - weight) + u64::from(second) * weight + denominator / 2;
    u8::try_from(weighted / denominator).unwrap_or(u8::MAX)
}

fn prepared_from_premultiplied_rgba(
    width: u32,
    height: u32,
    rgba: &[u8],
) -> Result<PreparedIcon, IconFailureReason> {
    let expected = pixel_bytes(width, height).ok_or(IconFailureReason::PixelBudgetExceeded)?;
    if rgba.len() != expected {
        return Err(IconFailureReason::MalformedImage);
    }
    let mut bgra = Vec::with_capacity(expected);
    for pixel in rgba.chunks_exact(4) {
        bgra.extend_from_slice(&[pixel[2], pixel[1], pixel[0], pixel[3]]);
    }
    PreparedIcon::from_premultiplied_bgra(width, height, bgra)
        .ok_or(IconFailureReason::MalformedImage)
}

fn validate_source_dimensions(width: f64, height: f64) -> Result<(), IconFailureReason> {
    if !width.is_finite()
        || !height.is_finite()
        || width <= 0.0
        || height <= 0.0
        || width > f64::from(MAX_SOURCE_DIMENSION_PX)
        || height > f64::from(MAX_SOURCE_DIMENSION_PX)
        || width * height > f64::from(MAX_SOURCE_PIXELS)
    {
        return Err(IconFailureReason::SourceDimensionsTooLarge);
    }
    Ok(())
}

fn target_size(scale: i32) -> Result<u32, IconFailureReason> {
    if !(MIN_ICON_SCALE..=MAX_ICON_SCALE).contains(&scale) {
        return Err(IconFailureReason::SourceDimensionsTooLarge);
    }
    ICON_LOGICAL_SIZE_PX
        .checked_mul(u32::try_from(scale).map_err(|_| IconFailureReason::SourceDimensionsTooLarge)?)
        .ok_or(IconFailureReason::SourceDimensionsTooLarge)
}

fn pixel_bytes(width: u32, height: u32) -> Option<usize> {
    let pixels = u64::from(width).checked_mul(u64::from(height))?;
    let bytes = pixels.checked_mul(4)?;
    usize::try_from(bytes).ok()
}

fn premultiply_channel(channel: u8, alpha: u8) -> u8 {
    let product = u16::from(channel) * u16::from(alpha) + 127;
    u8::try_from(product / 255).unwrap_or(u8::MAX)
}

fn icon_scale_count() -> usize {
    usize::try_from(MAX_ICON_SCALE - MIN_ICON_SCALE + 1).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use std::fmt::Write as _;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    use png::{BitDepth, ColorType, Encoder};
    use uuid::Uuid;

    use super::*;

    struct TempDirectory(PathBuf);

    impl TempDirectory {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "swirl-icon-catalog-test-{}-{}",
                std::process::id(),
                Uuid::new_v4()
            ));
            fs::create_dir_all(&path).expect("create unique temporary directory");
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }

        fn child(&self, relative: &str) -> PathBuf {
            self.0.join(relative)
        }

        fn write(&self, relative: &str, contents: impl AsRef<[u8]>) -> PathBuf {
            let path = self.child(relative);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).expect("create temporary parent directories");
            }
            fs::write(&path, contents).expect("write temporary fixture");
            path
        }
    }

    impl Drop for TempDirectory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn write_png(
        directory: &TempDirectory,
        relative: &str,
        width: u32,
        height: u32,
        color_type: ColorType,
        pixels: &[u8],
    ) -> PathBuf {
        let mut encoded = Vec::new();
        {
            let mut png_builder = Encoder::new(&mut encoded, width, height);
            png_builder.set_color(color_type);
            png_builder.set_depth(BitDepth::Eight);
            let mut writer = png_builder.write_header().expect("write PNG header");
            writer.write_image_data(pixels).expect("write PNG pixels");
        }
        directory.write(relative, encoded)
    }

    fn config_for_items(items: &str) -> ValidatedConfig {
        ValidatedConfig::parse(&format!(
            r#"
schemaVersion = 1
defaultMenu = "main"

[[menus]]
id = "main"
label = "Main"

{items}
"#
        ))
        .expect("valid icon test configuration")
    }

    fn explicit_item(id: &str, icon: &Path) -> String {
        format!(
            r#"[[menus.items]]
id = "{id}"
label = "Item"
icon = '{}'
action = {{ type = "exec", argv = ["true"] }}
"#,
            icon.display()
        )
    }

    #[cfg(unix)]
    fn desktop_item(id: &str, desktop_id: &str) -> String {
        format!(
            r#"[[menus.items]]
id = "{id}"
label = "Item"
action = {{ type = "desktopEntry", id = "{desktop_id}" }}
"#
        )
    }

    fn fixed_theme_index(inherits: &[&str]) -> String {
        let inherits = if inherits.is_empty() {
            String::new()
        } else {
            format!("Inherits={}\n", inherits.join(","))
        };
        format!(
            "[Icon Theme]\nName=Fixture\nDirectories=20x20/apps\n{inherits}\n[20x20/apps]\nSize=20\nType=Fixed\n"
        )
    }

    #[test]
    fn system_theme_is_captured_once_for_all_named_icons_and_scales() {
        let directory = TempDirectory::new();
        directory.write("icons/SystemTheme/index.theme", fixed_theme_index(&[]));
        write_png(
            &directory,
            "icons/SystemTheme/20x20/apps/marker.png",
            1,
            1,
            ColorType::Rgba,
            &[240, 20, 40, 255],
        );
        let config = config_for_items(&format!(
            "{}{}",
            explicit_item("first", Path::new("marker")),
            explicit_item("second", Path::new("marker"))
        ));
        let roots = IconSearchRoots::from_data_roots(&[directory.path().to_owned()], None, None);
        let calls = std::cell::Cell::new(0);
        let catalog = IconCatalog::prepare_with_search_roots(&config, &[], &roots, || {
            calls.set(calls.get() + 1);
            "SystemTheme".into()
        });
        assert_eq!(calls.get(), 1);
        assert_eq!(catalog.stats().resolved_source_count, 1);
        assert_eq!(catalog.stats().prepared_entry_count, 8);
        assert!(
            catalog
                .icon("first", 1)
                .unwrap()
                .pixels_bgra()
                .chunks_exact(4)
                .any(|pixel| pixel[2] > pixel[0] && pixel[2] > pixel[1])
        );
    }

    #[test]
    fn explicit_images_and_lucide_icons_do_not_query_desktop_settings() {
        let directory = TempDirectory::new();
        let file = write_png(
            &directory,
            "image.png",
            1,
            1,
            ColorType::Rgba,
            &[20, 30, 40, 255],
        );
        let config = config_for_items(&format!(
            "{}{}",
            explicit_item("image", &file),
            explicit_item("lucide", Path::new("lucide:folder"))
        ));
        let catalog = IconCatalog::prepare_with_search_roots(
            &config,
            &[],
            &IconSearchRoots::default(),
            || panic!("Direct artwork must not query desktop settings"),
        );
        assert_eq!(catalog.stats().prepared_entry_count, 8);
    }

    #[test]
    fn monochrome_recolor_preserves_alpha_and_colored_artwork() {
        let mut mono =
            PreparedIcon::from_premultiplied_bgra(2, 1, vec![0, 0, 0, 255, 0, 0, 0, 128]).unwrap();
        mono.recolor_monochrome();
        assert_eq!(
            &*mono.pixels_bgra,
            &[255, 255, 255, 255, 128, 128, 128, 128]
        );
        let mut color = PreparedIcon::from_premultiplied_bgra(1, 1, vec![0, 0, 128, 128]).unwrap();
        color.recolor_monochrome();
        assert_eq!(&*color.pixels_bgra, &[0, 0, 128, 128]);
    }

    #[test]
    fn twemoji_draws_local_color_vectors_at_every_scale_and_falls_back_for_unknowns() {
        let mut bytes = 0;
        let start = std::time::Instant::now();
        for text in ["🦊", "👨‍👩‍👧‍👦", "🇷🇸", "🧑🏿‍🚀", "🏳️‍🌈", "🎉", "🪇", "🍉"]
        {
            let icons = prepare_rich_scales(&format!("emoji:{text}"), &mut bytes, start);
            for (index, icon) in icons.iter().enumerate() {
                let icon = icon.as_ref().expect("Twemoji artwork available");
                let side = ICON_LOGICAL_SIZE_PX * u32::try_from(index + 1).unwrap();
                assert_eq!((icon.width(), icon.height()), (side, side));
                let mut pixels = icon.pixels_bgra().chunks_exact(4);
                assert!(
                    pixels.any(|pixel| pixel[3] > 0 && pixel[0].abs_diff(pixel[2]) > 20),
                    "{text}"
                );
            }
        }
        let used = bytes;
        for unknown in [
            "emoji:",
            "emoji:ab",
            "emoji:🦊🦊",
            "emoji:https://example.org/",
        ] {
            assert!(
                prepare_rich_scales(unknown, &mut bytes, start)
                    .iter()
                    .all(Option::is_none)
            );
        }
        assert_eq!(bytes, used);
    }

    #[test]
    fn embedded_svg_is_prepared_at_all_scales() {
        let config = ValidatedConfig::parse(r#"schemaVersion=1
defaultMenu="main"
[[menus]]
id="main"
label="Main"
[[menus.items]]
id="leaf"
label="Leaf"
icon="data:image/svg+xml,%3Csvg%20xmlns='http://www.w3.org/2000/svg'%20width='20'%20height='20'%3E%3Ccircle%20cx='10'%20cy='10'%20r='8'/%3E%3C/svg%3E"
action={type="exec",argv=["true"]}
"#).unwrap();
        let catalog = IconCatalog::prepare(&config);
        assert_eq!(catalog.stats().prepared_entry_count, 4);
        for scale in 1..=4 {
            assert!(
                catalog
                    .icon("leaf", scale)
                    .unwrap()
                    .pixels_bgra()
                    .chunks_exact(4)
                    .any(|pixel| pixel[0] > 0)
            );
        }
    }

    #[test]
    fn prepared_icon_validates_length_and_premultiplication() {
        assert!(PreparedIcon::from_premultiplied_bgra(1, 1, vec![1, 2, 3]).is_none());
        assert!(PreparedIcon::from_premultiplied_bgra(1, 1, vec![11, 0, 0, 10]).is_none());
        let icon = PreparedIcon::from_premultiplied_bgra(1, 1, vec![3, 2, 1, 10])
            .expect("valid premultiplied pixel");
        assert_eq!(icon.width(), 1);
        assert_eq!(icon.height(), 1);
        assert_eq!(icon.pixels_bgra(), [3, 2, 1, 10]);
        assert_eq!(
            format!("{icon:?}"),
            "PreparedIcon { width: 1, height: 1, pixel_bytes: 4 }"
        );
    }

    #[test]
    fn png_decoding_produces_scaled_premultiplied_bgra() {
        let directory = TempDirectory::new();
        let source = write_png(
            &directory,
            "alpha.png",
            1,
            1,
            ColorType::Rgba,
            &[255, 0, 0, 128],
        );
        let icon = prepare_source(&source, 2).expect("decode bounded PNG");
        assert_eq!((icon.width(), icon.height()), (40, 40));
        let center = (20 * 40 + 20) * 4;
        assert_eq!(&icon.pixels_bgra()[center..center + 4], &[0, 0, 128, 128]);
        assert!(
            icon.pixels_bgra().chunks_exact(4).all(|pixel| {
                pixel[0] <= pixel[3] && pixel[1] <= pixel[3] && pixel[2] <= pixel[3]
            })
        );
    }

    #[test]
    fn png_resize_preserves_aspect_ratio_on_a_transparent_canvas() {
        let directory = TempDirectory::new();
        let source = write_png(
            &directory,
            "wide.png",
            2,
            1,
            ColorType::Rgba,
            &[0, 255, 0, 255, 0, 255, 0, 255],
        );
        let icon = prepare_source(&source, 1).expect("decode wide PNG");
        assert!(icon.pixels_bgra()[..20 * 4].iter().all(|byte| *byte == 0));
        let center = (10 * 20 + 10) * 4;
        assert_eq!(&icon.pixels_bgra()[center..center + 4], &[0, 255, 0, 255]);
    }

    #[test]
    fn additional_raster_icons_preserve_aspect_ratio_and_alpha() {
        let directory = TempDirectory::new();
        for (filename, bytes, center_red, alpha) in [
            (
                "landscape.JPG",
                include_bytes!("../tests/fixtures/icons/landscape.jpg").as_slice(),
                254,
                255,
            ),
            (
                "landscape.webp",
                include_bytes!("../tests/fixtures/icons/landscape.webp").as_slice(),
                128,
                128,
            ),
            (
                "landscape-lossy.webp",
                include_bytes!("../tests/fixtures/icons/landscape-lossy.webp").as_slice(),
                128,
                128,
            ),
            (
                "landscape.jxl",
                include_bytes!("../tests/fixtures/icons/landscape.jxl").as_slice(),
                128,
                128,
            ),
            (
                "landscape-container.jxl",
                include_bytes!("../tests/fixtures/icons/landscape-container.jxl").as_slice(),
                128,
                128,
            ),
            (
                "landscape-icc.jxl",
                include_bytes!("../tests/fixtures/icons/landscape-icc.jxl").as_slice(),
                128,
                128,
            ),
            (
                "animated.webp",
                include_bytes!("../tests/fixtures/icons/animated.webp").as_slice(),
                128,
                128,
            ),
            (
                "animated-lossy.webp",
                include_bytes!("../tests/fixtures/icons/animated-lossy.webp").as_slice(),
                128,
                128,
            ),
            (
                "animated.jxl",
                include_bytes!("../tests/fixtures/icons/animated.jxl").as_slice(),
                128,
                128,
            ),
        ] {
            let source = directory.write(filename, bytes);
            let config = config_for_items(&explicit_item("leaf", &source));
            let catalog = IconCatalog::prepare(&config);
            for scale in MIN_ICON_SCALE..=MAX_ICON_SCALE {
                let icon = catalog
                    .icon("leaf", scale)
                    .unwrap_or_else(|| panic!("decode {filename}"));
                let side = usize::try_from(icon.width()).unwrap();
                assert_eq!(icon.width(), icon.height(), "{filename}");
                assert!(
                    icon.pixels_bgra()[..side * 4].iter().all(|&byte| byte == 0),
                    "{filename}"
                );
                let center = (side / 2 * side + side / 2) * 4;
                let pixel = &icon.pixels_bgra()[center..center + 4];
                assert_eq!(pixel[3], alpha, "{filename}");
                for (&actual, expected) in pixel[..3].iter().zip([0, 0, center_red]) {
                    assert!(actual.abs_diff(expected) <= 1, "{filename}: {pixel:?}");
                }
            }
        }
    }

    #[test]
    fn additional_raster_icon_names_keep_existing_precedence() {
        assert_eq!(
            icon_filenames("example"),
            [
                "example.png",
                "example.svg",
                "example.jpg",
                "example.jpeg",
                "example.webp",
                "example.jxl"
            ]
        );
        assert_eq!(icon_filenames("example.JPEG"), ["example.JPEG"]);
    }

    #[test]
    fn embedded_jpeg_xl_is_prepared_by_the_icon_catalog() {
        let config = config_for_items(
            r#"[[menus.items]]
id = "leaf"
label = "Leaf"
icon = "data:image/jxl;base64,/woIcLASCAAQADgASxiLFcJJQU5/AABAAAA="
action = { type = "exec", argv = ["true"] }"#,
        );
        let catalog = IconCatalog::prepare(&config);
        assert_eq!(catalog.stats().prepared_entry_count, 4);
        let icon = catalog.icon("leaf", 1).unwrap();
        let center = (10 * 20 + 10) * 4;
        assert_eq!(&icon.pixels_bgra()[center..center + 4], &[0, 0, 128, 128]);
    }

    #[test]
    fn bilinear_resize_interpolates_premultiplied_channels() {
        let source = samples_to_premultiplied_rgba(
            &[255, 255, 255, 0, 0, 0, 0, 255],
            ColorType::Rgba,
            false,
        )
        .expect("normalize PNG samples");
        let icon =
            resize_premultiplied_rgba(&source, 2, 1, 20).expect("resize premultiplied samples");
        assert!(
            icon.pixels_bgra()
                .chunks_exact(4)
                .all(|pixel| pixel[0] == 0 && pixel[1] == 0 && pixel[2] == 0)
        );
        let left_alpha = icon.pixels_bgra()[(10 * 20) * 4 + 3];
        let right_alpha = icon.pixels_bgra()[(10 * 20 + 19) * 4 + 3];
        assert!(left_alpha < right_alpha);
    }

    #[test]
    fn svg_decoding_centers_aspect_preserving_output() {
        let directory = TempDirectory::new();
        let source = directory.write(
            "tall.svg",
            br##"<svg xmlns="http://www.w3.org/2000/svg" width="10" height="20"><rect width="10" height="20" fill="#ff0000" fill-opacity="0.5"/></svg>"##,
        );
        let icon = prepare_source(&source, 1).expect("decode bounded SVG");
        let outside = (10 * 20 + 1) * 4;
        assert_eq!(&icon.pixels_bgra()[outside..outside + 4], &[0, 0, 0, 0]);
        let center = (10 * 20 + 10) * 4;
        let pixel = &icon.pixels_bgra()[center..center + 4];
        assert_eq!(&pixel[..2], &[0, 0]);
        assert!(pixel[2] > 120 && pixel[2] <= pixel[3]);
        assert!(pixel[3] > 120 && pixel[3] < 136);
    }

    #[test]
    fn svg_external_image_resolvers_are_disabled() {
        let directory = TempDirectory::new();
        let external = write_png(
            &directory,
            "external.png",
            1,
            1,
            ColorType::Rgba,
            &[255, 0, 0, 255],
        );
        let source = directory.write(
            "external.svg",
            format!(
                r#"<svg xmlns="http://www.w3.org/2000/svg" width="20" height="20"><image href="{}" width="20" height="20"/></svg>"#,
                external.display()
            ),
        );
        let icon = prepare_source(&source, 1).expect("parse SVG with ignored image href");
        assert!(icon.pixels_bgra().iter().all(|byte| *byte == 0));
    }

    #[test]
    fn malformed_unsupported_oversized_and_large_dimension_sources_fail_closed() {
        let directory = TempDirectory::new();
        let malformed = directory.write("broken.png", b"\x89PNG\r\n\x1a\nnot-png");
        assert_eq!(
            prepare_source(&malformed, 1),
            Err(IconFailureReason::MalformedImage)
        );
        let unsupported = directory.write("legacy.xpm", b"/* XPM */");
        assert_eq!(
            prepare_source(&unsupported, 1),
            Err(IconFailureReason::UnsupportedFormat)
        );
        let oversized = directory.child("oversized.svg");
        let file = File::create(&oversized).expect("create sparse oversized source");
        file.set_len(u64::try_from(MAX_ENCODED_ICON_BYTES + 1).expect("limit fits u64"))
            .expect("size sparse source");
        assert_eq!(
            prepare_source(&oversized, 1),
            Err(IconFailureReason::EncodedSourceTooLarge)
        );
        let dimensions = directory.write(
            "dimensions.svg",
            br#"<svg xmlns="http://www.w3.org/2000/svg" width="2049" height="1"/>"#,
        );
        assert_eq!(
            prepare_source(&dimensions, 1),
            Err(IconFailureReason::SourceDimensionsTooLarge)
        );
    }

    #[test]
    fn lucide_names_render_without_installed_themes_at_every_scale() {
        let config = config_for_items(
            r#"[[menus.items]]
id = "rocket"
label = "Rocket"
icon = "lucide:rocket"
action = { type = "exec", argv = ["true"] }
[[menus.items]]
id = "alias"
label = "Alert"
icon = "lucide:alert-circle"
action = { type = "exec", argv = ["true"] }
[[menus.items]]
id = "canonical"
label = "Alert"
icon = "lucide:circle-alert"
action = { type = "exec", argv = ["true"] }"#,
        );
        let catalog = IconCatalog::prepare_with_roots(&config, &[], None, "hicolor");
        for scale in MIN_ICON_SCALE..=MAX_ICON_SCALE {
            let icon = catalog
                .icon("rocket", scale)
                .expect("bundled Lucide artwork");
            assert_eq!(icon.width(), 20 * u32::try_from(scale).unwrap());
            assert!(icon.pixels_bgra().chunks_exact(4).any(|pixel| pixel[3] > 0));
            assert!(
                icon.pixels_bgra()
                    .chunks_exact(4)
                    .all(|pixel| pixel[..3] == [pixel[3]; 3])
            );
            assert_eq!(
                catalog.icon("alias", scale).unwrap().pixels_bgra(),
                catalog.icon("canonical", scale).unwrap().pixels_bgra(),
            );
        }
        assert_eq!(catalog.stats().fallback_entry_count, 0);
    }

    #[test]
    fn unknown_lucide_names_use_the_normal_fallback() {
        let config = config_for_items(
            r#"[[menus.items]]
id = "missing"
label = "Missing"
icon = "lucide:no-such-icon"
action = { type = "exec", argv = ["true"] }"#,
        );
        let catalog = IconCatalog::prepare_with_roots(&config, &[], None, "hicolor");
        assert!(catalog.icon("missing", 1).is_none());
        assert_eq!(catalog.stats().fallback_entry_count, 4);
    }

    #[test]
    fn explicit_paths_are_prepared_for_all_scales_and_survive_source_removal() {
        let directory = TempDirectory::new();
        let source = write_png(
            &directory,
            "icon.png",
            1,
            1,
            ColorType::Rgba,
            &[1, 2, 3, 255],
        );
        let config = config_for_items(&explicit_item("item", &source));
        let catalog = IconCatalog::prepare_with_roots(&config, &[], None, "hicolor");
        fs::remove_file(source).expect("remove source after preprocessing");

        for scale in MIN_ICON_SCALE..=MAX_ICON_SCALE {
            let icon = catalog.icon("item", scale).expect("prepared exact scale");
            assert_eq!(
                icon.width(),
                ICON_LOGICAL_SIZE_PX * u32::try_from(scale).expect("positive scale")
            );
        }
        assert!(catalog.icon("item", 0).is_none());
        assert!(catalog.icon("item", 5).is_none());
        assert_eq!(catalog.stats().prepared_entry_count, 4);
        assert_eq!(catalog.stats().fallback_entry_count, 0);
    }

    #[test]
    fn file_thumbnails_match_the_catalog_and_enforce_its_bounds() {
        let directory = TempDirectory::new();
        let path = write_png(
            &directory,
            "thumbnail.png",
            1,
            1,
            ColorType::Rgba,
            &[90, 90, 90, 128],
        );
        let config = config_for_items(&explicit_item("item", &path));
        let catalog = IconCatalog::prepare_with_roots(&config, &[], None, "hicolor");
        for scale in MIN_ICON_SCALE..=MAX_ICON_SCALE {
            let thumbnail = PreparedIcon::from_file(&path, scale).unwrap();
            assert_eq!(Some(&thumbnail), catalog.icon("item", scale));
        }
        assert!(PreparedIcon::from_file(Path::new("thumbnail.png"), 2).is_err());
        assert!(PreparedIcon::from_file(directory.path(), 2).is_err());
        assert!(PreparedIcon::from_file(&path, 0).is_err());
        assert!(PreparedIcon::from_file(&path, 5).is_err());
    }

    #[test]
    fn duplicate_sources_reuse_the_same_prepared_allocations() {
        let directory = TempDirectory::new();
        let source = write_png(
            &directory,
            "shared.png",
            1,
            1,
            ColorType::Rgba,
            &[10, 20, 30, 255],
        );
        let items = format!(
            "{}\n{}",
            explicit_item("first", &source),
            explicit_item("second", &source)
        );
        let config = config_for_items(&items);
        let catalog = IconCatalog::prepare_with_roots(&config, &[], None, "hicolor");
        for scale_index in 0..icon_scale_count() {
            let first = catalog.icons["first"][scale_index]
                .as_ref()
                .expect("first cached icon");
            let second = catalog.icons["second"][scale_index]
                .as_ref()
                .expect("second cached icon");
            assert!(Arc::ptr_eq(first, second));
        }
        assert_eq!(catalog.stats().resolved_source_count, 1);
        assert_eq!(catalog.stats().prepared_entry_count, 8);
        assert_eq!(
            catalog.stats().cached_pixel_bytes,
            (1_u32..=4)
                .map(|scale| pixel_bytes(20 * scale, 20 * scale).expect("bounded size"))
                .sum::<usize>()
        );
    }

    #[test]
    fn missing_icons_become_content_free_fallbacks() {
        let directory = TempDirectory::new();
        let missing = directory.child("private-secret-icon.svg");
        let config = config_for_items(&explicit_item("item", &missing));
        let catalog = IconCatalog::prepare_with_roots(&config, &[], None, "hicolor");
        assert!(catalog.icon("item", 1).is_none());
        assert_eq!(catalog.stats().fallback_entry_count, 4);
        assert_eq!(catalog.stats().failed_attempt_count, 4);
        assert!(!format!("{catalog:?}").contains("private-secret"));
        assert!(!format!("{:?}", IconFailureReason::SourceUnavailable).contains("private"));
        assert!(
            !IconFailureReason::SourceUnavailable
                .to_string()
                .contains("private")
        );
    }

    #[test]
    fn a_bad_image_at_one_scale_does_not_mask_other_sizes() {
        let root = TempDirectory::new();
        root.write(
            "icons/Theme/index.theme",
            b"[Icon Theme]\nName=Theme\nDirectories=small,large\n\n\
              [small]\nSize=20\nType=Fixed\n\n[large]\nSize=20\nScale=2\nType=Fixed\n",
        );
        root.write("icons/Theme/small/shared.png", b"invalid image");
        write_png(
            &root,
            "icons/Theme/large/shared.png",
            1,
            1,
            ColorType::Rgba,
            &[30, 40, 50, 255],
        );
        let config = config_for_items(&explicit_item("item", Path::new("shared")));
        let catalog =
            IconCatalog::prepare_with_roots(&config, &[root.path().to_owned()], None, "Theme");
        assert!(catalog.icon("item", 1).is_none());
        for scale in 2..=4 {
            assert!(catalog.icon("item", scale).is_some());
        }
        assert_eq!(catalog.stats().fallback_entry_count, 1);
        assert_eq!(catalog.stats().failed_attempt_count, 1);
    }

    #[test]
    fn distinct_spec_limit_and_pixel_budget_are_enforced() {
        let directory = TempDirectory::new();
        let mut source = String::new();
        for index in 0..=MAX_UNIQUE_ICON_SPECS {
            let icon = directory.child(&format!("missing-{index}.svg"));
            write!(
                source,
                r#"
[[menus]]
id = "menu-{index}"
label = "Menu"

[[menus.items]]
id = "item-{index}"
label = "Item"
icon = '{}'
action = {{ type = "exec", argv = ["true"] }}
"#,
                icon.display()
            )
            .expect("append menu fixture");
        }
        let config = ValidatedConfig::parse(&format!(
            "schemaVersion = 1\ndefaultMenu = \"menu-0\"\n{source}"
        ))
        .expect("valid many-menu configuration");
        let catalog = IconCatalog::prepare_with_roots(&config, &[], None, "hicolor");
        assert_eq!(catalog.stats().unique_spec_count, MAX_UNIQUE_ICON_SPECS);
        assert_eq!(catalog.stats().rejected_spec_count, 1);
        assert!(catalog.stats().cached_pixel_bytes <= MAX_ICON_PIXEL_BYTES);
    }

    #[test]
    #[cfg(unix)]
    fn desktop_entry_lookup_is_exact_nested_and_xdg_root_ordered() {
        let first = TempDirectory::new();
        let second = TempDirectory::new();
        first.write(
            "applications/org-example.desktop",
            b"[Desktop Entry]\nType=Application\nName=First\nExec=true\n",
        );
        second.write(
            "applications/org-example.desktop",
            b"[Desktop Entry]\nType=Application\nName=Second\nExec=true\nIcon=second-icon\n",
        );
        assert_eq!(
            desktop_icon_reference(
                "org-example.desktop",
                &[first.path().to_owned(), second.path().to_owned()]
            ),
            Err(IconFailureReason::DesktopMetadataUnavailable)
        );

        let icon = first.child("nested-icon.svg");
        first.write(
            "applications/vendor/tool.desktop",
            format!(
                "[Desktop Entry]\nType=Application\nName=Nested\nExec=true\nIcon={}\n",
                icon.display()
            ),
        );
        assert_eq!(
            desktop_icon_reference("vendor-tool.desktop", &[first.path().to_owned()]),
            Ok(icon.display().to_string())
        );
    }

    #[test]
    #[cfg(unix)]
    fn desktop_entry_icon_metadata_feeds_catalog_preprocessing() {
        let directory = TempDirectory::new();
        let icon = write_png(
            &directory,
            "application.png",
            1,
            1,
            ColorType::Rgba,
            &[10, 20, 30, 255],
        );
        directory.write(
            "applications/example.desktop",
            format!(
                "[Desktop Entry]\nType=Application\nName=Example\nExec=true\nIcon={}\n",
                icon.display()
            ),
        );
        let config = config_for_items(&desktop_item("application", "example.desktop"));
        let catalog = IconCatalog::prepare_with_roots(
            &config,
            &[directory.path().to_owned()],
            None,
            "hicolor",
        );
        assert!(catalog.icon("application", 1).is_some());
        assert_eq!(catalog.stats().requested_item_count, 1);
    }

    #[test]
    #[cfg(unix)]
    fn desktop_entry_icon_metadata_is_validated_before_catalog_caching() {
        let directory = TempDirectory::new();
        let oversized = format!(
            "private-{}",
            "x".repeat(swirl_core::menu::MAX_ICON_REFERENCE_BYTES)
        );
        directory.write(
            "applications/oversized.desktop",
            format!(
                "[Desktop Entry]\nType=Application\nName=Oversized\nExec=true\nIcon={oversized}\n"
            ),
        );
        let mut controlled =
            b"[Desktop Entry]\nType=Application\nName=Control\nExec=true\nIcon=private-".to_vec();
        controlled.push(0x07);
        controlled.extend_from_slice(b"-control\n");
        directory.write("applications/control.desktop", controlled);

        for desktop_id in ["oversized.desktop", "control.desktop"] {
            assert_eq!(
                desktop_icon_reference(desktop_id, &[directory.path().to_owned()]),
                Err(IconFailureReason::DesktopMetadataUnavailable)
            );
        }

        let items = format!(
            "{}\n{}",
            desktop_item("oversized", "oversized.desktop"),
            desktop_item("control", "control.desktop")
        );
        let config = config_for_items(&items);
        let catalog = IconCatalog::prepare_with_roots(
            &config,
            &[directory.path().to_owned()],
            None,
            "hicolor",
        );
        assert_eq!(catalog.stats().requested_item_count, 2);
        assert_eq!(catalog.stats().unique_spec_count, 0);
        assert_eq!(catalog.stats().fallback_entry_count, 8);
        assert!(!format!("{catalog:?}").contains("private-"));
    }

    #[test]
    fn icon_search_roots_prioritize_user_legacy_then_global_locations() {
        let user = TempDirectory::new();
        let legacy = TempDirectory::new();
        let global = TempDirectory::new();
        let roots = IconSearchRoots::from_data_roots(
            &[user.path().to_owned(), global.path().to_owned()],
            Some(user.path()),
            Some(legacy.path()),
        );
        assert_eq!(
            roots.themes,
            [
                user.child("icons"),
                legacy.path().to_owned(),
                global.child("icons")
            ]
        );
        assert_eq!(
            roots.pixmaps,
            [
                user.child("pixmaps"),
                global.child("pixmaps"),
                #[cfg(unix)]
                PathBuf::from("/usr/share/pixmaps")
            ]
        );
    }

    #[test]
    fn direct_configured_theme_across_roots_beats_higher_priority_parent() {
        let higher = TempDirectory::new();
        let lower = TempDirectory::new();
        higher.write("icons/Child/index.theme", fixed_theme_index(&["Parent"]));
        higher.write("icons/Parent/index.theme", fixed_theme_index(&[]));
        let parent = write_png(
            &higher,
            "icons/Parent/20x20/apps/shared.png",
            1,
            1,
            ColorType::Rgba,
            &[255, 0, 0, 255],
        );
        let child = write_png(
            &lower,
            "icons/Child/20x20/apps/shared.png",
            1,
            1,
            ColorType::Rgba,
            &[0, 255, 0, 255],
        );

        let resolved = resolve_theme_icon(
            &[higher.child("icons"), lower.child("icons")],
            "Child",
            "shared",
            1,
        )
        .expect("resolve direct configured-theme icon");
        assert_eq!(resolved, fs::canonicalize(child).expect("canonical child"));
        assert_ne!(
            resolved,
            fs::canonicalize(parent).expect("canonical parent")
        );
    }

    #[test]
    fn direct_theme_lookup_preserves_xdg_root_priority() {
        let higher = TempDirectory::new();
        let lower = TempDirectory::new();
        higher.write("icons/Theme/index.theme", fixed_theme_index(&[]));
        lower.write("icons/Theme/index.theme", fixed_theme_index(&[]));
        let first = write_png(
            &higher,
            "icons/Theme/20x20/apps/shared.png",
            1,
            1,
            ColorType::Rgba,
            &[10, 20, 30, 255],
        );
        write_png(
            &lower,
            "icons/Theme/20x20/apps/shared.png",
            1,
            1,
            ColorType::Rgba,
            &[30, 20, 10, 255],
        );

        assert_eq!(
            resolve_theme_icon(
                &[higher.child("icons"), lower.child("icons")],
                "Theme",
                "shared",
                1,
            ),
            Some(fs::canonicalize(first).expect("canonical first root icon"))
        );
    }

    #[test]
    fn exact_size_in_a_lower_root_beats_a_far_size_in_a_higher_root() {
        let higher = TempDirectory::new();
        let lower = TempDirectory::new();
        let index = b"[Icon Theme]\nName=Theme\nDirectories=48x48/apps,20x20/apps\n\n[48x48/apps]\nSize=48\nType=Fixed\n\n[20x20/apps]\nSize=20\nType=Fixed\n";
        higher.write("icons/Theme/index.theme", index);
        lower.write("icons/Theme/index.theme", index);
        let far = write_png(
            &higher,
            "icons/Theme/48x48/apps/shared.png",
            1,
            1,
            ColorType::Rgba,
            &[255, 0, 0, 255],
        );
        let exact = write_png(
            &lower,
            "icons/Theme/20x20/apps/shared.png",
            1,
            1,
            ColorType::Rgba,
            &[0, 255, 0, 255],
        );

        let resolved = resolve_theme_icon(
            &[higher.child("icons"), lower.child("icons")],
            "Theme",
            "shared",
            1,
        )
        .expect("resolve exact-size icon");
        assert_eq!(resolved, fs::canonicalize(exact).expect("canonical exact"));
        assert_ne!(resolved, fs::canonicalize(far).expect("canonical far"));
    }

    #[test]
    fn nearest_theme_match_preserves_directory_root_and_extension_order() {
        let first = TempDirectory::new();
        let second = TempDirectory::new();
        let roots = [first.child("icons"), second.child("icons")];
        first.write(
            "icons/Theme/index.theme",
            b"[Icon Theme]\nName=Theme\nDirectories=exact,far,larger,smaller\n\n\
              [exact]\nSize=20\nType=Fixed\n\n[far]\nSize=48\nType=Fixed\n\n\
              [larger]\nSize=24\nType=Fixed\n\n[smaller]\nSize=16\nType=Fixed\n",
        );
        // A directory with the requested name cannot satisfy the exact match.
        fs::create_dir_all(first.child("icons/Theme/exact/shared.png")).unwrap();
        first.write("icons/Theme/far/shared.png", []);
        first.write("icons/Theme/smaller/shared.png", []);
        let earlier = second.write("icons/Theme/larger/shared.png", []);
        assert_eq!(
            resolve_theme_icon(&roots, "Theme", "shared", 1),
            Some(fs::canonicalize(earlier).unwrap())
        );
        let higher_root = first.write("icons/Theme/larger/shared.svg", []);
        assert_eq!(
            resolve_theme_icon(&roots, "Theme", "shared", 1),
            Some(fs::canonicalize(higher_root).unwrap())
        );
        let png = first.write("icons/Theme/larger/shared.png", []);
        assert_eq!(
            resolve_theme_icon(&roots, "Theme", "shared", 1),
            Some(fs::canonicalize(png).unwrap())
        );
    }

    #[test]
    fn exact_phase_requires_matching_directory_scale() {
        let higher = TempDirectory::new();
        let lower = TempDirectory::new();
        let index = b"[Icon Theme]\nName=Theme\nDirectories=40x40/apps,20x20@2/apps\n\n[40x40/apps]\nSize=40\nScale=1\nType=Fixed\n\n[20x20@2/apps]\nSize=20\nScale=2\nType=Fixed\n";
        higher.write("icons/Theme/index.theme", index);
        let wrong_scale = write_png(
            &higher,
            "icons/Theme/40x40/apps/shared.png",
            1,
            1,
            ColorType::Rgba,
            &[255, 0, 0, 255],
        );
        let exact = write_png(
            &lower,
            "icons/Theme/20x20@2/apps/shared.png",
            1,
            1,
            ColorType::Rgba,
            &[0, 255, 0, 255],
        );

        let resolved = resolve_theme_icon(
            &[higher.child("icons"), lower.child("icons")],
            "Theme",
            "shared",
            2,
        )
        .expect("resolve matching-scale directory");
        assert_eq!(resolved, fs::canonicalize(exact).expect("canonical exact"));
        assert_ne!(
            resolved,
            fs::canonicalize(wrong_scale).expect("canonical wrong-scale")
        );
    }

    #[test]
    fn only_the_first_usable_theme_index_controls_inheritance() {
        let higher = TempDirectory::new();
        let lower = TempDirectory::new();
        higher.write(
            "icons/Theme/index.theme",
            fixed_theme_index(&["FirstParent"]),
        );
        lower.write(
            "icons/Theme/index.theme",
            fixed_theme_index(&["SecondParent"]),
        );
        lower.write("icons/SecondParent/index.theme", fixed_theme_index(&[]));
        write_png(
            &lower,
            "icons/SecondParent/20x20/apps/second-only.png",
            1,
            1,
            ColorType::Rgba,
            &[1, 2, 3, 255],
        );

        assert_eq!(
            resolve_theme_icon(
                &[higher.child("icons"), lower.child("icons")],
                "Theme",
                "second-only",
                1,
            ),
            None
        );
    }

    #[test]
    fn malformed_higher_priority_index_does_not_mask_a_usable_lower_one() {
        let higher = TempDirectory::new();
        let lower = TempDirectory::new();
        higher.write(
            "icons/Theme/index.theme",
            b"[Icon Theme]\nName=Broken\nDirectories=missing-section\n",
        );
        lower.write("icons/Theme/index.theme", fixed_theme_index(&[]));
        let icon = write_png(
            &lower,
            "icons/Theme/20x20/apps/usable.png",
            1,
            1,
            ColorType::Rgba,
            &[1, 2, 3, 255],
        );

        assert_eq!(
            resolve_theme_icon(
                &[higher.child("icons"), lower.child("icons")],
                "Theme",
                "usable",
                1,
            ),
            Some(fs::canonicalize(icon).expect("canonical usable icon"))
        );
    }

    #[test]
    fn multi_level_inheritance_resolves_across_all_xdg_roots() {
        let first = TempDirectory::new();
        let second = TempDirectory::new();
        let third = TempDirectory::new();
        first.write("icons/Child/index.theme", fixed_theme_index(&["Middle"]));
        second.write("icons/Middle/index.theme", fixed_theme_index(&["Parent"]));
        third.write("icons/Parent/index.theme", fixed_theme_index(&[]));
        let inherited = write_png(
            &third,
            "icons/Parent/20x20/apps/inherited.png",
            1,
            1,
            ColorType::Rgba,
            &[90, 80, 70, 255],
        );

        assert_eq!(
            resolve_theme_icon(
                &[
                    first.child("icons"),
                    second.child("icons"),
                    third.child("icons")
                ],
                "Child",
                "inherited",
                1,
            ),
            Some(fs::canonicalize(inherited).expect("canonical inherited icon"))
        );
    }

    #[test]
    fn inheritance_cycles_terminate_without_a_match() {
        let first = TempDirectory::new();
        let second = TempDirectory::new();
        first.write("icons/A/index.theme", fixed_theme_index(&["B"]));
        second.write("icons/B/index.theme", fixed_theme_index(&["A"]));

        assert_eq!(
            resolve_theme_icon(
                &[first.child("icons"), second.child("icons")],
                "A",
                "missing",
                1,
            ),
            None
        );
    }

    #[test]
    fn hicolor_is_considered_only_after_all_non_hicolor_inheritance() {
        let directory = TempDirectory::new();
        directory.write(
            "icons/Child/index.theme",
            fixed_theme_index(&["hicolor", "Parent"]),
        );
        directory.write("icons/Parent/index.theme", fixed_theme_index(&[]));
        let parent = write_png(
            &directory,
            "icons/Parent/20x20/apps/shared.png",
            1,
            1,
            ColorType::Rgba,
            &[1, 2, 3, 255],
        );
        directory.write("icons/hicolor/index.theme", fixed_theme_index(&[]));
        let hicolor = write_png(
            &directory,
            "icons/hicolor/20x20/apps/shared.png",
            1,
            1,
            ColorType::Rgba,
            &[3, 2, 1, 255],
        );
        let roots = [directory.child("icons")];

        let resolved = resolve_theme_icon(&roots, "Child", "shared", 1)
            .expect("resolve non-hicolor inherited icon first");
        assert_eq!(
            resolved,
            fs::canonicalize(parent).expect("canonical parent")
        );
        assert_ne!(
            resolved,
            fs::canonicalize(&hicolor).expect("canonical hicolor")
        );
        assert_eq!(
            resolve_theme_icon(&roots, "Missing", "shared", 1),
            Some(fs::canonicalize(hicolor).expect("canonical final fallback"))
        );
    }

    #[test]
    fn theme_lookup_follows_inheritance() {
        let directory = TempDirectory::new();
        directory.write(
            "icons/Parent/index.theme",
            b"[Icon Theme]\nName=Parent\nDirectories=20x20/apps\n\n[20x20/apps]\nSize=20\nType=Fixed\n",
        );
        let icon = write_png(
            &directory,
            "icons/Parent/20x20/apps/unique-user-priority-icon.png",
            1,
            1,
            ColorType::Rgba,
            &[90, 80, 70, 255],
        );
        directory.write(
            "icons/Child/index.theme",
            b"[Icon Theme]\nName=Child\nDirectories=20x20/apps\nInherits=Parent\n\n[20x20/apps]\nSize=20\nType=Fixed\n",
        );
        let resolved = resolve_theme_icon(
            &[directory.child("icons")],
            "Child",
            "unique-user-priority-icon",
            1,
        )
        .expect("resolve inherited icon");
        assert_eq!(
            resolved,
            fs::canonicalize(icon).expect("canonical fixture path")
        );

        let items = r#"[[menus.items]]
id = "themed"
label = "Themed"
icon = "unique-user-priority-icon"
action = { type = "exec", argv = ["true"] }
"#;
        let config = config_for_items(items);
        let catalog =
            IconCatalog::prepare_with_roots(&config, &[], Some(directory.path()), "Child");
        assert!(catalog.icon("themed", 1).is_some());
    }

    #[test]
    fn unsafe_theme_directories_and_relative_icon_paths_are_rejected() {
        let directory = TempDirectory::new();
        directory.write(
            "icons/Evil/index.theme",
            b"[Icon Theme]\nName=Evil\nDirectories=../../outside\n\n[../../outside]\nSize=20\nType=Fixed\n",
        );
        let roots = IconSearchRoots {
            themes: vec![directory.child("icons")],
            pixmaps: Vec::new(),
        };
        assert!(resolve_theme_icon(&roots.themes, "Evil", "icon", 1).is_none());
        assert_eq!(
            resolve_icon_source("../icon", "Evil", 1, &roots),
            Err(IconFailureReason::SourceUnavailable)
        );
        assert_eq!(
            resolve_icon_source(".", "Evil", 1, &roots),
            Err(IconFailureReason::SourceUnavailable)
        );
        assert_eq!(
            resolve_icon_source("icon", "..", 1, &roots),
            Err(IconFailureReason::SourceUnavailable)
        );
    }

    #[test]
    fn inherited_theme_names_use_the_configured_theme_character_rules() {
        let directory = TempDirectory::new();
        directory.write(
            "icons/Child/index.theme",
            "[Icon Theme]\nName=Child\nDirectories=20x20/apps\nInherits=Parent Theme,Téma,.,..,Parent\n\n[20x20/apps]\nSize=20\nType=Fixed\n",
        );
        let index = parse_user_theme_index(&directory.child("icons/Child"))
            .expect("parse bounded theme fixture");
        assert_eq!(index.inherits, ["Parent"]);
        assert!(!is_safe_theme_name(&"x".repeat(MAX_ICON_THEME_BYTES + 1)));
    }

    #[cfg(unix)]
    #[test]
    fn absolute_symlink_is_canonicalized_to_a_regular_source() {
        use std::os::unix::fs::symlink;

        let directory = TempDirectory::new();
        let target = write_png(
            &directory,
            "target.png",
            1,
            1,
            ColorType::Rgba,
            &[1, 2, 3, 255],
        );
        let link = directory.child("link.png");
        symlink(&target, &link).expect("create icon symlink");
        assert_eq!(
            resolve_icon_source(
                link.to_str().expect("UTF-8 test path"),
                "hicolor",
                1,
                &IconSearchRoots::default(),
            ),
            Ok(fs::canonicalize(target).expect("canonical target"))
        );
    }

    #[test]
    fn test_catalog_constructor_keeps_accessors_allocation_free() {
        let icon = PreparedIcon::from_premultiplied_bgra(1, 1, vec![0, 0, 0, 0])
            .expect("transparent premultiplied icon");
        let catalog = IconCatalog::for_test([(("item".to_owned(), 1), icon)]);
        assert_eq!(catalog.icon("item", 1).map(PreparedIcon::width), Some(1));
        assert!(catalog.icon("other", 1).is_none());
    }
}
