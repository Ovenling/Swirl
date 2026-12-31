//! Deterministic, bounded preparation and compositing for swirl labels.
//!
//! Use one font, either the explicit `SWIRL_FONT` or bundled Inter Regular.
//! This keeps startup cost and label layout independent of host font discovery.

use std::env;
use std::path::Path;

use cosmic_text::{
    Attrs, Buffer, Color, Family, FontSystem, Metrics, Shaping, SwashCache, Wrap, fontdb,
};
use thiserror::Error;
use unicode_segmentation::UnicodeSegmentation;

use crate::config::{MAX_LABEL_BYTES, MAX_LABEL_GRAPHEMES};

const FONT_ENVIRONMENT: &str = "SWIRL_FONT";
const MAX_LABELS: usize = 32;
const MAX_INTEGER_SCALE: i32 = 8;
const MAX_WIDTH_LOGICAL_PX: f32 = 512.0;
const MAX_FONT_SIZE_LOGICAL_PX: f32 = 64.0;
const LINE_HEIGHT_FACTOR: f32 = 1.25;
const MAX_GLYPH_OVERHANG_LOGICAL_PX: f32 = 4.0;
const MAX_MASK_PIXELS: usize = 4 * 1024 * 1024;
const MAX_TOTAL_MASK_PIXELS: usize = 8 * 1024 * 1024;
const ELLIPSIS: &str = "…";

/// A deterministic text renderer backed by exactly one configured font source.
pub(crate) struct LabelRenderer {
    font_system: FontSystem,
    swash_cache: SwashCache,
    family: String,
    source: fontdb::Source,
}

impl LabelRenderer {
    /// Load the selected font, defaulting to the bundled Inter face.
    ///
    /// Errors deliberately omit the environment value so paths never enter
    /// ordinary daemon diagnostics.
    pub(crate) fn from_env() -> Result<Self, LabelRendererError> {
        match env::var_os(FONT_ENVIRONMENT).filter(|value| !value.is_empty()) {
            Some(path) => Self::from_path(Path::new(&path)),
            None => Self::inter(),
        }
    }

    fn from_path(path: &Path) -> Result<Self, LabelRendererError> {
        if !path.is_absolute() || !path.is_file() {
            return Err(LabelRendererError::FontUnavailable);
        }

        Self::from_source(fontdb::Source::File(path.to_path_buf()))
    }

    pub(crate) fn inter() -> Result<Self, LabelRendererError> {
        Self::from_source(fontdb::Source::Binary(std::sync::Arc::new(
            crate::INTER_REGULAR,
        )))
    }

    fn from_source(source: fontdb::Source) -> Result<Self, LabelRendererError> {
        let mut database = fontdb::Database::new();
        let face_ids = database.load_font_source(source.clone());
        let family = face_ids
            .iter()
            .find_map(|face_id| database.face(*face_id))
            .and_then(|face| face.families.first())
            .map(|(family, _language)| family.clone())
            .ok_or(LabelRendererError::FontUnavailable)?;

        // The generic families are kept deterministic too. Attrs below names
        // the face explicitly, while these assignments cover shaping fallback
        // inside the database without admitting another source.
        database.set_sans_serif_family(&family);
        database.set_serif_family(&family);
        database.set_monospace_family(&family);

        Ok(Self {
            font_system: FontSystem::new_with_locale_and_db("en-US".to_owned(), database),
            swash_cache: SwashCache::new(),
            family,
            source,
        })
    }

    /// Shapes, ellipsizes, and rasterizes ordered single-line labels.
    ///
    /// Dimensions and masks are in physical buffer pixels. `max_width_logical`
    /// and `font_size_logical` are logical pixels and are multiplied by the
    /// validated integer output scale before shaping.
    pub(crate) fn prepare_labels(
        &mut self,
        labels: &[&str],
        scale: i32,
        max_width_logical: f32,
        font_size_logical: f32,
    ) -> Result<PreparedLabels, LabelRendererError> {
        validate_labels(labels)?;
        let parameters = RenderParameters::new(scale, max_width_logical, font_size_logical)?;
        let mut prepared = Vec::with_capacity(labels.len());
        let mut total_mask_pixels = 0_usize;

        for label in labels {
            let mut parameters = parameters;
            let mut size = font_size_logical;
            let rendered = loop {
                let buffer = self.shape(label, parameters.metrics)?;
                if Self::width(&buffer)? <= parameters.max_width_px {
                    break self.rasterize_shaped(label, parameters, &buffer)?;
                }
                if size <= 8.0 {
                    let text = self.ellipsize(label, parameters)?;
                    break self.rasterize(&text, parameters)?;
                }
                size = (size - 0.5).max(8.0);
                parameters = RenderParameters::new(scale, max_width_logical, size)?;
            };
            total_mask_pixels = total_mask_pixels
                .checked_add(rendered.mask.len())
                .ok_or(LabelRendererError::MaskLimitExceeded)?;
            if total_mask_pixels > MAX_TOTAL_MASK_PIXELS {
                return Err(LabelRendererError::MaskLimitExceeded);
            }
            prepared.push(rendered);
        }

        Ok(PreparedLabels {
            labels: prepared,
            scale,
        })
    }

    /// Center labels wrap to three centered lines, shrinking from 13 to 8 px
    /// before truncating only when the minimum size still cannot contain them.
    pub(crate) fn prepare_center_labels(
        &mut self,
        labels: &[&str],
        scale: i32,
        width: f32,
        size: f32,
    ) -> Result<PreparedLabels, LabelRendererError> {
        validate_labels(labels)?;
        let mut prepared = Vec::new();
        let mut total_pixels = 0_usize;
        for label in labels {
            let mut font_size = size;
            let rendered = loop {
                let mut parameters = RenderParameters::new(scale, width, font_size)?;
                parameters.lines = 3;
                parameters.max_mask_height_px += parameters.metrics.line_height * 2.0;
                let buffer = self.shape_block(label, parameters)?;
                if Self::block_fits(&buffer, parameters) {
                    break self.rasterize_shaped(label, parameters, &buffer)?;
                }
                if font_size > 8.0 {
                    font_size = (font_size - 0.5).max(8.0);
                    continue;
                }
                let mut ends = vec![0];
                ends.extend(label.grapheme_indices(true).map(|(i, g)| i + g.len()));
                let mut lo = 0;
                let mut hi = ends.len() - 1;
                while lo < hi {
                    let mid = lo + (hi - lo).div_ceil(2);
                    let candidate =
                        self.shape_block(&ellipsized_prefix(label, ends[mid]), parameters)?;
                    if Self::block_fits(&candidate, parameters) {
                        lo = mid;
                    } else {
                        hi = mid - 1;
                    }
                }
                break self.rasterize(&ellipsized_prefix(label, ends[lo]), parameters)?;
            };
            total_pixels = total_pixels
                .checked_add(rendered.mask.len())
                .ok_or(LabelRendererError::MaskLimitExceeded)?;
            if total_pixels > MAX_TOTAL_MASK_PIXELS {
                return Err(LabelRendererError::MaskLimitExceeded);
            }
            prepared.push(rendered);
        }
        Ok(PreparedLabels {
            labels: prepared,
            scale,
        })
    }

    fn block_fits(buffer: &Buffer, parameters: RenderParameters) -> bool {
        buffer
            .layout_runs()
            .enumerate()
            .all(|(line, run)| line < parameters.lines && run.line_w <= parameters.max_width_px)
    }

    fn shape_block(
        &mut self,
        text: &str,
        parameters: RenderParameters,
    ) -> Result<Buffer, LabelRendererError> {
        let mut buffer = Buffer::new(&mut self.font_system, parameters.metrics);
        buffer.set_wrap(&mut self.font_system, Wrap::WordOrGlyph);
        buffer.set_size(&mut self.font_system, Some(parameters.max_width_px), None);
        buffer.set_text(
            &mut self.font_system,
            text,
            &Attrs::new().family(Family::Name(&self.family)),
            Shaping::Advanced,
            None,
        );
        for line in &mut buffer.lines {
            line.set_align(Some(cosmic_text::Align::Center));
        }
        buffer.shape_until_scroll(&mut self.font_system, false);
        if buffer.layout_runs().next().is_none() {
            return Err(LabelRendererError::ShapingFailed);
        }
        Ok(buffer)
    }

    fn ellipsize(
        &mut self,
        text: &str,
        parameters: RenderParameters,
    ) -> Result<String, LabelRendererError> {
        if self.measure(ELLIPSIS, parameters.metrics)? > parameters.max_width_px {
            return Ok(String::new());
        }

        let mut grapheme_ends = Vec::with_capacity(text.graphemes(true).count() + 1);
        grapheme_ends.push(0);
        grapheme_ends.extend(
            text.grapheme_indices(true)
                .map(|(start, grapheme)| start + grapheme.len()),
        );

        // Widths are practically monotonic for a prefix followed by the same
        // ellipsis. Reshaping every candidate is still required for ligatures
        // and bidirectional context, so a bounded binary search avoids doing up
        // to 64 complete shaping passes per label.
        let mut lower = 0_usize;
        let mut upper = grapheme_ends.len() - 1;
        while lower < upper {
            let middle = lower + (upper - lower).div_ceil(2);
            let candidate = ellipsized_prefix(text, grapheme_ends[middle]);
            if self.measure(&candidate, parameters.metrics)? <= parameters.max_width_px {
                lower = middle;
            } else {
                upper = middle - 1;
            }
        }

        Ok(ellipsized_prefix(text, grapheme_ends[lower]))
    }

    fn measure(&mut self, text: &str, metrics: Metrics) -> Result<f32, LabelRendererError> {
        Self::width(&self.shape(text, metrics)?)
    }

    fn width(buffer: &Buffer) -> Result<f32, LabelRendererError> {
        let width = buffer
            .layout_runs()
            .map(|run| run.line_w)
            .fold(0.0_f32, f32::max);
        if width.is_finite() {
            Ok(width)
        } else {
            Err(LabelRendererError::ShapingFailed)
        }
    }

    fn recipe(&self, text: &str, parameters: RenderParameters) -> LabelRecipe {
        LabelRecipe {
            text: text.to_owned(),
            parameters,
            source: self.source.clone(),
        }
    }

    fn rasterize(
        &mut self,
        display_text: &str,
        parameters: RenderParameters,
    ) -> Result<PreparedLabel, LabelRendererError> {
        if display_text.is_empty() {
            return Ok(PreparedLabel {
                recipe: Some(self.recipe(display_text, parameters)),
                #[cfg(test)]
                display_text: display_text.to_owned(),
                width: 0,
                height: 0,
                mask: Vec::new(),
            });
        }

        let buffer = if parameters.lines > 1 {
            self.shape_block(display_text, parameters)?
        } else {
            self.shape(display_text, parameters.metrics)?
        };
        self.rasterize_shaped(display_text, parameters, &buffer)
    }

    fn rasterize_shaped(
        &mut self,
        display_text: &str,
        parameters: RenderParameters,
        buffer: &Buffer,
    ) -> Result<PreparedLabel, LabelRendererError> {
        let mut bounds = PixelBounds::default();
        buffer.draw(
            &mut self.font_system,
            &mut self.swash_cache,
            Color::rgb(255, 255, 255),
            |x, y, width, height, color| {
                if color.a() > 0 {
                    bounds.include(x, y, width, height);
                }
            },
        );

        let Some((min_x, min_y, width, height)) = bounds.dimensions()? else {
            return Ok(PreparedLabel {
                recipe: Some(self.recipe(display_text, parameters)),
                #[cfg(test)]
                display_text: display_text.to_owned(),
                width: 0,
                height: 0,
                mask: Vec::new(),
            });
        };
        validate_mask_dimensions(width, height, parameters)?;
        let pixel_count = usize::try_from(width)
            .ok()
            .and_then(|width| {
                usize::try_from(height)
                    .ok()
                    .and_then(|height| width.checked_mul(height))
            })
            .ok_or(LabelRendererError::MaskLimitExceeded)?;
        if pixel_count > MAX_MASK_PIXELS {
            return Err(LabelRendererError::MaskLimitExceeded);
        }
        let mut mask = vec![0_u8; pixel_count];

        buffer.draw(
            &mut self.font_system,
            &mut self.swash_cache,
            Color::rgb(255, 255, 255),
            |x, y, callback_width, callback_height, color| {
                blend_alpha_rect(
                    &mut mask,
                    width,
                    height,
                    x - min_x,
                    y - min_y,
                    callback_width,
                    callback_height,
                    color.a(),
                );
            },
        );

        Ok(PreparedLabel {
            recipe: Some(self.recipe(display_text, parameters)),
            #[cfg(test)]
            display_text: display_text.to_owned(),
            width,
            height,
            mask,
        })
    }

    fn shape(&mut self, text: &str, metrics: Metrics) -> Result<Buffer, LabelRendererError> {
        let mut buffer = Buffer::new(&mut self.font_system, metrics);
        buffer.set_wrap(&mut self.font_system, Wrap::None);
        buffer.set_size(&mut self.font_system, None, Some(metrics.line_height));
        let attrs = Attrs::new().family(Family::Name(&self.family));
        buffer.set_text(&mut self.font_system, text, &attrs, Shaping::Advanced, None);
        buffer.shape_until_scroll(&mut self.font_system, false);
        if buffer.layout_runs().next().is_some() {
            Ok(buffer)
        } else {
            Err(LabelRendererError::ShapingFailed)
        }
    }
}

#[derive(Clone, Copy)]
struct RenderParameters {
    lines: usize,
    max_width_px: f32,
    max_mask_width_px: f32,
    max_mask_height_px: f32,
    metrics: Metrics,
}

impl RenderParameters {
    fn new(
        scale: i32,
        max_width_logical: f32,
        font_size_logical: f32,
    ) -> Result<Self, LabelRendererError> {
        if !(1..=MAX_INTEGER_SCALE).contains(&scale)
            || !max_width_logical.is_finite()
            || max_width_logical <= 0.0
            || max_width_logical > MAX_WIDTH_LOGICAL_PX
            || !font_size_logical.is_finite()
            || font_size_logical <= 0.0
            || font_size_logical > MAX_FONT_SIZE_LOGICAL_PX
        {
            return Err(LabelRendererError::InvalidParameters);
        }
        let scale =
            f32::from(u16::try_from(scale).map_err(|_| LabelRendererError::InvalidParameters)?);
        let font_size = font_size_logical * scale;
        let line_height = font_size * LINE_HEIGHT_FACTOR;
        let max_width_px = max_width_logical * scale;
        let overhang = MAX_GLYPH_OVERHANG_LOGICAL_PX * scale;
        let max_mask_width_px = max_width_px + overhang;
        let max_mask_height_px = line_height + overhang;
        if !font_size.is_finite()
            || !line_height.is_finite()
            || !max_width_px.is_finite()
            || !max_mask_width_px.is_finite()
            || !max_mask_height_px.is_finite()
        {
            return Err(LabelRendererError::InvalidParameters);
        }
        Ok(Self {
            lines: 1,
            max_width_px,
            max_mask_width_px,
            max_mask_height_px,
            metrics: Metrics::new(font_size, line_height),
        })
    }
}

fn validate_mask_dimensions(
    width: u32,
    height: u32,
    parameters: RenderParameters,
) -> Result<(), LabelRendererError> {
    if f64::from(width) > f64::from(parameters.max_mask_width_px)
        || f64::from(height) > f64::from(parameters.max_mask_height_px)
    {
        return Err(LabelRendererError::MaskLimitExceeded);
    }
    Ok(())
}

/// A shaped label's text and size, retained for rasterization at display density.
#[derive(Clone)]
pub(crate) struct LabelRecipe {
    text: String,
    parameters: RenderParameters,
    source: fontdb::Source,
}
impl LabelRecipe {
    pub(crate) fn renderer(&self) -> Result<LabelRenderer, LabelRendererError> {
        LabelRenderer::from_source(self.source.clone())
    }

    pub(crate) fn rasterize(
        &self,
        renderer: &mut LabelRenderer,
        factor: f32,
    ) -> Result<PreparedLabel, LabelRendererError> {
        if !factor.is_finite() || !(0.01..=32.0).contains(&factor) {
            return Err(LabelRendererError::InvalidParameters);
        }
        let mut p = self.parameters;
        p.metrics = Metrics::new(p.metrics.font_size * factor, p.metrics.line_height * factor);
        p.max_width_px *= factor;
        p.max_mask_width_px = p.max_mask_width_px * factor + 4.0;
        p.max_mask_height_px = p.max_mask_height_px * factor + 4.0;
        renderer.rasterize(&self.text, p)
    }
}

/// Ordered, physical-pixel label masks for one layout width and scale.
pub(crate) struct PreparedLabels {
    labels: Vec<PreparedLabel>,
    scale: i32,
}

impl PreparedLabels {
    pub(crate) fn len(&self) -> usize {
        self.labels.len()
    }

    #[cfg(test)]
    pub(crate) fn is_empty(&self) -> bool {
        self.labels.is_empty()
    }

    pub(crate) fn get(&self, index: usize) -> Option<&PreparedLabel> {
        self.labels.get(index)
    }

    pub(crate) const fn scale(&self) -> i32 {
        self.scale
    }
}

/// One tightly bounded, row-major alpha mask in physical buffer pixels.
pub(crate) struct PreparedLabel {
    pub(crate) recipe: Option<LabelRecipe>,
    #[cfg(test)]
    display_text: String,
    width: u32,
    height: u32,
    mask: Vec<u8>,
}

impl PreparedLabel {
    pub(crate) const fn width(&self) -> u32 {
        self.width
    }

    pub(crate) const fn height(&self) -> u32 {
        self.height
    }

    pub(crate) fn mask(&self) -> &[u8] {
        &self.mask
    }
}

/// Blends a prepared alpha mask into premultiplied little-endian ARGB8888.
///
/// `color_rgba` is straight RGBA. The destination byte order is BGRA, matching
/// the daemon's existing `wl_shm::Format::Argb8888` canvas on little-endian
/// Linux. Signed placement is clipped before any slice index is constructed.
#[cfg(test)]
pub(crate) fn blend_mask_bgra(
    canvas: &mut [u8],
    canvas_width: i32,
    canvas_height: i32,
    x: i32,
    y: i32,
    label: &PreparedLabel,
    color_rgba: [u8; 4],
) -> Result<(), LabelRendererError> {
    let canvas_width = usize::try_from(canvas_width)
        .ok()
        .filter(|width| *width > 0)
        .ok_or(LabelRendererError::InvalidCanvas)?;
    let canvas_height = usize::try_from(canvas_height)
        .ok()
        .filter(|height| *height > 0)
        .ok_or(LabelRendererError::InvalidCanvas)?;
    let required_bytes = canvas_width
        .checked_mul(canvas_height)
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or(LabelRendererError::InvalidCanvas)?;
    if canvas.len() < required_bytes {
        return Err(LabelRendererError::InvalidCanvas);
    }

    let label_width = usize::try_from(label.width).map_err(|_| LabelRendererError::InvalidMask)?;
    let label_height =
        usize::try_from(label.height).map_err(|_| LabelRendererError::InvalidMask)?;
    if label_width
        .checked_mul(label_height)
        .is_none_or(|pixels| pixels != label.mask.len())
    {
        return Err(LabelRendererError::InvalidMask);
    }
    if label.mask.is_empty() || color_rgba[3] == 0 {
        return Ok(());
    }

    let x = i64::from(x);
    let y = i64::from(y);
    let destination_width =
        i64::try_from(canvas_width).map_err(|_| LabelRendererError::InvalidCanvas)?;
    let destination_height =
        i64::try_from(canvas_height).map_err(|_| LabelRendererError::InvalidCanvas)?;
    let source_width = i64::from(label.width);
    let source_height = i64::from(label.height);
    let source_left = (-x).max(0).min(source_width);
    let source_top = (-y).max(0).min(source_height);
    let source_right = (destination_width - x).max(0).min(source_width);
    let source_bottom = (destination_height - y).max(0).min(source_height);
    if source_left >= source_right || source_top >= source_bottom {
        return Ok(());
    }

    for source_y in source_top..source_bottom {
        for source_x in source_left..source_right {
            let source_index = usize::try_from(source_y)
                .ok()
                .and_then(|row| row.checked_mul(label_width))
                .and_then(|row| {
                    usize::try_from(source_x)
                        .ok()
                        .and_then(|column| row.checked_add(column))
                })
                .ok_or(LabelRendererError::InvalidMask)?;
            let mask_alpha = label.mask[source_index];
            if mask_alpha == 0 {
                continue;
            }

            let destination_x =
                usize::try_from(x + source_x).map_err(|_| LabelRendererError::InvalidCanvas)?;
            let destination_y =
                usize::try_from(y + source_y).map_err(|_| LabelRendererError::InvalidCanvas)?;
            let destination_index = destination_y
                .checked_mul(canvas_width)
                .and_then(|row| row.checked_add(destination_x))
                .and_then(|pixel| pixel.checked_mul(4))
                .ok_or(LabelRendererError::InvalidCanvas)?;
            blend_pixel_bgra(
                &mut canvas[destination_index..destination_index + 4],
                mask_alpha,
                color_rgba,
            );
        }
    }

    Ok(())
}

fn validate_labels(labels: &[&str]) -> Result<(), LabelRendererError> {
    if labels.is_empty() || labels.len() > MAX_LABELS {
        return Err(LabelRendererError::InvalidLabels);
    }
    for label in labels {
        if label.trim().is_empty()
            || label.trim() != *label
            || label.chars().any(char::is_control)
            || label.len() > MAX_LABEL_BYTES
            || label.graphemes(true).count() > MAX_LABEL_GRAPHEMES
        {
            return Err(LabelRendererError::InvalidLabels);
        }
    }
    Ok(())
}

fn ellipsized_prefix(text: &str, end: usize) -> String {
    let mut display = String::with_capacity(end + ELLIPSIS.len());
    display.push_str(&text[..end]);
    display.push_str(ELLIPSIS);
    display
}

#[derive(Default)]
struct PixelBounds {
    min_x: Option<i64>,
    min_y: Option<i64>,
    max_x: Option<i64>,
    max_y: Option<i64>,
}

impl PixelBounds {
    fn include(&mut self, x: i32, y: i32, width: u32, height: u32) {
        if width == 0 || height == 0 {
            return;
        }
        let left = i64::from(x);
        let top = i64::from(y);
        let right = left.saturating_add(i64::from(width));
        let bottom = top.saturating_add(i64::from(height));
        self.min_x = Some(self.min_x.map_or(left, |current| current.min(left)));
        self.min_y = Some(self.min_y.map_or(top, |current| current.min(top)));
        self.max_x = Some(self.max_x.map_or(right, |current| current.max(right)));
        self.max_y = Some(self.max_y.map_or(bottom, |current| current.max(bottom)));
    }

    fn dimensions(&self) -> Result<Option<(i32, i32, u32, u32)>, LabelRendererError> {
        let (Some(min_x), Some(min_y), Some(max_x), Some(max_y)) =
            (self.min_x, self.min_y, self.max_x, self.max_y)
        else {
            return Ok(None);
        };
        let width = max_x
            .checked_sub(min_x)
            .and_then(|value| u32::try_from(value).ok())
            .ok_or(LabelRendererError::MaskLimitExceeded)?;
        let height = max_y
            .checked_sub(min_y)
            .and_then(|value| u32::try_from(value).ok())
            .ok_or(LabelRendererError::MaskLimitExceeded)?;
        let min_x = i32::try_from(min_x).map_err(|_| LabelRendererError::MaskLimitExceeded)?;
        let min_y = i32::try_from(min_y).map_err(|_| LabelRendererError::MaskLimitExceeded)?;
        Ok(Some((min_x, min_y, width, height)))
    }
}

#[allow(clippy::too_many_arguments)]
fn blend_alpha_rect(
    mask: &mut [u8],
    mask_width: u32,
    mask_height: u32,
    x: i32,
    y: i32,
    width: u32,
    height: u32,
    source_alpha: u8,
) {
    if source_alpha == 0 {
        return;
    }
    let mask_width_i64 = i64::from(mask_width);
    let mask_height_i64 = i64::from(mask_height);
    for offset_y in 0..height {
        let destination_y = i64::from(y) + i64::from(offset_y);
        if !(0..mask_height_i64).contains(&destination_y) {
            continue;
        }
        for offset_x in 0..width {
            let destination_x = i64::from(x) + i64::from(offset_x);
            if !(0..mask_width_i64).contains(&destination_x) {
                continue;
            }
            let index = usize::try_from(destination_y).expect("clipped alpha row is non-negative")
                * usize::try_from(mask_width).expect("mask width fits usize")
                + usize::try_from(destination_x).expect("clipped alpha column is non-negative");
            mask[index] = alpha_source_over(source_alpha, mask[index]);
        }
    }
}

fn alpha_source_over(source: u8, destination: u8) -> u8 {
    let inverse = 255_u32 - u32::from(source);
    let value = u32::from(source) + (u32::from(destination) * inverse + 127) / 255;
    u8::try_from(value.min(255)).expect("source-over alpha remains in range")
}

#[cfg(test)]
fn blend_pixel_bgra(destination: &mut [u8], mask_alpha: u8, color_rgba: [u8; 4]) {
    let source_alpha = (u32::from(mask_alpha) * u32::from(color_rgba[3]) + 127) / 255;
    let inverse = 255_u32 - source_alpha;
    let source_channel = |channel: u8| (u32::from(channel) * source_alpha + 127) / 255;
    let blend_channel = |source: u32, destination: u8| {
        let value = source + (u32::from(destination) * inverse + 127) / 255;
        u8::try_from(value.min(255)).expect("premultiplied source-over remains in range")
    };

    destination[0] = blend_channel(source_channel(color_rgba[2]), destination[0]);
    destination[1] = blend_channel(source_channel(color_rgba[1]), destination[1]);
    destination[2] = blend_channel(source_channel(color_rgba[0]), destination[2]);
    destination[3] = blend_channel(source_alpha, destination[3]);
}

/// Content-free failures suitable for ordinary daemon logs.
#[derive(Clone, Copy, Debug, Eq, Error, PartialEq)]
pub(crate) enum LabelRendererError {
    #[error("label font is unavailable")]
    FontUnavailable,
    #[error("label collection is invalid")]
    InvalidLabels,
    #[error("label rendering parameters are invalid")]
    InvalidParameters,
    #[error("label shaping failed")]
    ShapingFailed,
    #[error("label mask exceeds renderer limits")]
    MaskLimitExceeded,
    #[cfg(test)]
    #[error("label mask is invalid")]
    InvalidMask,
    #[cfg(test)]
    #[error("label canvas is invalid")]
    InvalidCanvas,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn renderer_from_test_environment() -> LabelRenderer {
        LabelRenderer::from_env()
            .expect("SWIRL_FONT must name the explicit test font; use the Nix dev shell")
    }

    fn fixture_label(width: u32, height: u32, mask: Vec<u8>) -> PreparedLabel {
        PreparedLabel {
            recipe: None,
            #[cfg(test)]
            display_text: "fixture".to_owned(),
            width,
            height,
            mask,
        }
    }

    #[test]
    fn bundled_inter_is_a_working_label_font() {
        let mut renderer = LabelRenderer::inter().unwrap();
        assert!(renderer.family.starts_with("Inter"));
        renderer
            .prepare_labels(&["Swirl", "Меню"], 1, 120., 14.)
            .unwrap();
    }

    #[test]
    fn center_labels_wrap_and_shrink_before_ellipsizing() {
        let mut renderer = renderer_from_test_environment();
        let wrapped = renderer
            .prepare_center_labels(&["A label with several words"], 1, 96.0, 13.0)
            .unwrap();
        assert_eq!(wrapped.labels[0].display_text, "A label with several words");
        assert!(wrapped.labels[0].height > 17);
        let text = "W".repeat(30);
        let shrunk = renderer
            .prepare_center_labels(&[&text], 1, 96.0, 13.0)
            .unwrap();
        assert_eq!(shrunk.labels[0].display_text, text);
        assert!(shrunk.labels[0].height < 44);
        for scale in [1, 2, 4] {
            let labels = renderer
                .prepare_center_labels(&[&"W".repeat(64)], scale, 96.0, 13.0)
                .unwrap();
            assert!(labels.labels[0].width <= 100 * u32::try_from(scale).unwrap());
            assert!(labels.labels[0].height <= 53 * u32::try_from(scale).unwrap());
        }
    }

    #[test]
    fn rejects_blank_control_surrounded_or_oversized_labels() {
        assert_eq!(validate_labels(&[]), Err(LabelRendererError::InvalidLabels));
        for invalid in ["", " ", " leading", "trailing ", "line\nbreak"] {
            assert_eq!(
                validate_labels(&[invalid]),
                Err(LabelRendererError::InvalidLabels)
            );
        }
        let too_many_bytes = "é".repeat(MAX_LABEL_BYTES / 2 + 1);
        let too_many_graphemes = "x".repeat(MAX_LABEL_GRAPHEMES + 1);
        assert_eq!(
            validate_labels(&[&too_many_bytes]),
            Err(LabelRendererError::InvalidLabels)
        );
        assert_eq!(
            validate_labels(&[&too_many_graphemes]),
            Err(LabelRendererError::InvalidLabels)
        );
        assert!(validate_labels(&["Browser", "Привет"]).is_ok());
    }

    #[test]
    fn parameters_reject_non_finite_or_unbounded_values() {
        for (scale, width, size) in [
            (0, 100.0, 12.0),
            (MAX_INTEGER_SCALE + 1, 100.0, 12.0),
            (1, f32::NAN, 12.0),
            (1, 0.0, 12.0),
            (1, MAX_WIDTH_LOGICAL_PX + 1.0, 12.0),
            (1, 100.0, f32::INFINITY),
            (1, 100.0, 0.0),
            (1, 100.0, MAX_FONT_SIZE_LOGICAL_PX + 1.0),
        ] {
            assert!(matches!(
                RenderParameters::new(scale, width, size),
                Err(LabelRendererError::InvalidParameters)
            ));
        }
    }

    #[test]
    fn glyph_masks_cannot_escape_the_bounded_layout_area() {
        let parameters = RenderParameters::new(1, 42.0, 11.0).unwrap();
        assert!(validate_mask_dimensions(46, 17, parameters).is_ok());
        assert_eq!(
            validate_mask_dimensions(47, 17, parameters),
            Err(LabelRendererError::MaskLimitExceeded)
        );
        assert_eq!(
            validate_mask_dimensions(46, 18, parameters),
            Err(LabelRendererError::MaskLimitExceeded)
        );
    }

    #[test]
    fn grapheme_prefix_never_splits_a_combining_sequence() {
        let text = "a\u{301}bc";
        let ends = text
            .grapheme_indices(true)
            .map(|(start, grapheme)| start + grapheme.len())
            .collect::<Vec<_>>();
        assert_eq!(ellipsized_prefix(text, ends[0]), "a\u{301}…");
    }

    #[test]
    fn source_over_blends_straight_rgba_into_premultiplied_bgra() {
        let label = fixture_label(1, 1, vec![128]);
        let mut canvas = vec![25, 50, 100, 128];
        blend_mask_bgra(&mut canvas, 1, 1, 0, 0, &label, [100, 200, 50, 128]).unwrap();

        // Effective source alpha is about 25%; the destination is already
        // premultiplied and is attenuated by the remaining 75%.
        assert_eq!(canvas, vec![32, 87, 100, 160]);
    }

    #[test]
    fn blending_clips_negative_placement_and_preserves_guard_bytes() {
        let label = fixture_label(2, 2, vec![255; 4]);
        let mut canvas = vec![0_u8; 2 * 2 * 4 + 8];
        canvas[16..].fill(0xA5);
        blend_mask_bgra(&mut canvas, 2, 2, -1, -1, &label, [255, 0, 0, 255]).unwrap();

        assert_eq!(&canvas[..4], &[0, 0, 255, 255]);
        assert!(canvas[4..16].iter().all(|byte| *byte == 0));
        assert!(canvas[16..].iter().all(|byte| *byte == 0xA5));
    }

    #[test]
    fn blending_outside_canvas_is_a_noop() {
        let label = fixture_label(2, 2, vec![255; 4]);
        let mut canvas = vec![7_u8; 4 * 4 * 4];
        let original = canvas.clone();
        blend_mask_bgra(
            &mut canvas,
            4,
            4,
            i32::MIN,
            i32::MAX,
            &label,
            [255, 255, 255, 255],
        )
        .unwrap();
        assert_eq!(canvas, original);
    }

    #[test]
    fn explicit_font_shapes_ellipsizes_and_preserves_order() {
        let mut renderer = renderer_from_test_environment();
        let prepared = renderer
            .prepare_labels(&["First very long label", "Second"], 1, 48.0, 12.0)
            .unwrap();
        assert_eq!(prepared.len(), 2);
        assert!(!prepared.is_empty());
        assert_eq!(prepared.scale(), 1);
        assert!(prepared.labels[0].display_text.ends_with(ELLIPSIS));
        assert_eq!(prepared.labels[1].display_text, "Second");
        assert!(
            prepared
                .get(0)
                .is_some_and(|label| !label.mask().is_empty())
        );
    }

    #[test]
    fn recipes_rasterize_glyphs_at_fractional_display_density() {
        let mut renderer = renderer_from_test_environment();
        let source = renderer
            .prepare_labels(&["No-op 225°"], 2, 100.0, 13.0)
            .unwrap();
        let recipe = source.get(0).unwrap().recipe.as_ref().unwrap();
        let scaled = recipe.rasterize(&mut renderer, 0.625).unwrap();
        let expected = renderer
            .prepare_labels(&["No-op 225°"], 1, 125.0, 16.25)
            .unwrap();
        let expected = expected.get(0).unwrap();
        assert_eq!(scaled.display_text, expected.display_text);
        assert_eq!(
            (scaled.width, scaled.height),
            (expected.width, expected.height)
        );
        assert_eq!(scaled.mask, expected.mask);
        assert!(recipe.rasterize(&mut renderer, f32::NAN).is_err());
        assert!(recipe.rasterize(&mut renderer, 33.0).is_err());
    }

    #[test]
    fn physical_masks_grow_with_integer_scale() {
        let mut renderer = renderer_from_test_environment();
        let one = renderer.prepare_labels(&["Scale"], 1, 100.0, 12.0).unwrap();
        let two = renderer.prepare_labels(&["Scale"], 2, 100.0, 12.0).unwrap();
        let one = one.get(0).unwrap();
        let two = two.get(0).unwrap();
        assert!(two.width() > one.width());
        assert!(two.height() > one.height());
        assert_eq!(one.mask().len(), (one.width() * one.height()) as usize);
        assert_eq!(two.mask().len(), (two.width() * two.height()) as usize);
    }

    #[test]
    fn utf8_and_rtl_labels_shape_when_the_explicit_font_permits() {
        let mut renderer = renderer_from_test_environment();
        let prepared = renderer
            .prepare_labels(&["Привет", "שלום"], 1, 120.0, 14.0)
            .unwrap();
        assert_eq!(prepared.labels[0].display_text, "Привет");
        assert_eq!(prepared.labels[1].display_text, "שלום");
        assert!(prepared.labels.iter().all(|label| !label.mask.is_empty()));
    }
}
