//! Frozen pre-egui pixel renderer, compiled only for differential tests.

use super::*;

pub(super) fn canvas_layout(canvas: &[u8], width: i32, height: i32) -> Option<CanvasLayout> {
    let width = usize::try_from(width).ok().filter(|width| *width > 0)?;
    let height = usize::try_from(height).ok().filter(|height| *height > 0)?;
    let required = width
        .checked_mul(height)?
        .checked_mul(BYTES_PER_PIXEL as usize)?;
    (canvas.len() >= required).then_some(CanvasLayout { width, height })
}

#[allow(clippy::too_many_arguments)]
pub(super) fn draw_menu_icons(
    canvas: &mut [u8],
    width: i32,
    height: i32,
    scale: i32,
    origin: Point,
    selected: Option<usize>,
    items: &[MenuItem],
    icons: &IconCatalog,
) {
    let Some(layout) = canvas_layout(canvas, width, height) else {
        return;
    };
    for (index, item) in items.iter().enumerate() {
        let Some(placement) = icon_placement(origin, index, items.len()) else {
            continue;
        };
        let Some(destination) = icon_destination_rect(placement, scale) else {
            continue;
        };
        if let Some(icon) = icons.icon(item.id(), scale) {
            composite_prepared_icon(canvas, layout, destination, icon);
        } else {
            draw_fallback_icon(canvas, layout, destination, selected == Some(index));
        }
    }
}

pub(super) fn composite_prepared_icon(
    canvas: &mut [u8],
    layout: CanvasLayout,
    destination: PixelRect,
    icon: &PreparedIcon,
) {
    let Some(source_width) = usize::try_from(icon.width())
        .ok()
        .filter(|width| *width > 0)
    else {
        return;
    };
    let Some(source_height) = usize::try_from(icon.height())
        .ok()
        .filter(|height| *height > 0)
    else {
        return;
    };
    let source = icon.pixels_bgra();
    let Some(source_bytes) = source_width
        .checked_mul(source_height)
        .and_then(|pixels| pixels.checked_mul(BYTES_PER_PIXEL as usize))
    else {
        return;
    };
    if source.len() != source_bytes || destination.width <= 0 || destination.height <= 0 {
        return;
    }

    let left = i64::from(destination.x).max(0);
    let top = i64::from(destination.y).max(0);
    let right = i64::from(destination.x)
        .saturating_add(i64::from(destination.width))
        .min(i64::try_from(layout.width).unwrap_or(i64::MAX));
    let bottom = i64::from(destination.y)
        .saturating_add(i64::from(destination.height))
        .min(i64::try_from(layout.height).unwrap_or(i64::MAX));
    if left >= right || top >= bottom {
        return;
    }
    let target_width = usize::try_from(destination.width).expect("positive target width fits");
    let target_height = usize::try_from(destination.height).expect("positive target height fits");
    for destination_y in top..bottom {
        let relative_y = usize::try_from(destination_y - i64::from(destination.y))
            .expect("clipped destination y is non-negative");
        let source_y = relative_y.saturating_mul(source_height) / target_height;
        for destination_x in left..right {
            let relative_x = usize::try_from(destination_x - i64::from(destination.x))
                .expect("clipped destination x is non-negative");
            let source_x = relative_x.saturating_mul(source_width) / target_width;
            let Some(source_index) = source_y
                .checked_mul(source_width)
                .and_then(|row| row.checked_add(source_x))
                .and_then(|pixel| pixel.checked_mul(BYTES_PER_PIXEL as usize))
            else {
                continue;
            };
            let Some(destination_index) = usize::try_from(destination_y)
                .ok()
                .and_then(|row| row.checked_mul(layout.width))
                .and_then(|row| {
                    usize::try_from(destination_x)
                        .ok()
                        .and_then(|column| row.checked_add(column))
                })
                .and_then(|pixel| pixel.checked_mul(BYTES_PER_PIXEL as usize))
            else {
                continue;
            };
            source_over_premultiplied_bgra(
                &mut canvas[destination_index..destination_index + BYTES_PER_PIXEL as usize],
                &source[source_index..source_index + BYTES_PER_PIXEL as usize],
            );
        }
    }
}

pub(super) fn draw_fallback_icon(
    canvas: &mut [u8],
    layout: CanvasLayout,
    destination: PixelRect,
    selected: bool,
) {
    if destination.width <= 0 || destination.height <= 0 {
        return;
    }
    let left = destination.x.max(0);
    let top = destination.y.max(0);
    let right = destination
        .x
        .saturating_add(destination.width)
        .min(i32::try_from(layout.width).unwrap_or(i32::MAX));
    let bottom = destination
        .y
        .saturating_add(destination.height)
        .min(i32::try_from(layout.height).unwrap_or(i32::MAX));
    let color = if selected {
        premultiplied_bgra(10, 18, 34, 245)
    } else {
        premultiplied_bgra(232, 239, 252, 235)
    };
    let target_width = usize::try_from(destination.width).expect("positive target width fits");
    let target_height = usize::try_from(destination.height).expect("positive target height fits");
    let grid_size = usize::try_from(ICON_LOGICAL_SIZE_PX).expect("icon size fits usize");
    for destination_y in top..bottom {
        let relative_y = usize::try_from(destination_y - destination.y)
            .expect("clipped destination y is non-negative");
        let grid_y = relative_y.saturating_mul(grid_size) / target_height;
        for destination_x in left..right {
            let relative_x = usize::try_from(destination_x - destination.x)
                .expect("clipped destination x is non-negative");
            let grid_x = relative_x.saturating_mul(grid_size) / target_width;
            if !fallback_grid_hit(grid_x, grid_y) {
                continue;
            }
            let Some(index) = usize::try_from(destination_y)
                .ok()
                .and_then(|row| row.checked_mul(layout.width))
                .and_then(|row| {
                    usize::try_from(destination_x)
                        .ok()
                        .and_then(|column| row.checked_add(column))
                })
                .and_then(|pixel| pixel.checked_mul(BYTES_PER_PIXEL as usize))
            else {
                continue;
            };
            source_over_premultiplied_bgra(
                &mut canvas[index..index + BYTES_PER_PIXEL as usize],
                &color,
            );
        }
    }
}

pub(super) fn fallback_grid_hit(x: usize, y: usize) -> bool {
    let in_cell = |coordinate| (3..8).contains(&coordinate) || (12..17).contains(&coordinate);
    in_cell(x) && in_cell(y)
}

pub(super) fn source_over_premultiplied_bgra(destination: &mut [u8], source: &[u8]) {
    debug_assert_eq!(destination.len(), BYTES_PER_PIXEL as usize);
    debug_assert_eq!(source.len(), BYTES_PER_PIXEL as usize);
    let source_alpha = source[3];
    if source_alpha == 0 {
        return;
    }
    if source_alpha == u8::MAX {
        destination.copy_from_slice(source);
        return;
    }
    let inverse_alpha = u8::MAX - source_alpha;
    for (destination_channel, source_channel) in destination.iter_mut().zip(source) {
        let destination_contribution =
            (u16::from(*destination_channel) * u16::from(inverse_alpha) + 127) / 255;
        let result = u16::from(*source_channel).saturating_add(destination_contribution);
        *destination_channel = u8::try_from(result.min(u16::from(u8::MAX)))
            .expect("clamped source-over channel fits u8");
    }
}

pub(super) fn draw_menu_labels(
    canvas: &mut [u8],
    width: i32,
    height: i32,
    scale: i32,
    origin: Point,
    selected: Option<usize>,
    prepared: &PreparedMenuLabels,
) -> Result<(), LabelRendererError> {
    debug_assert_eq!(prepared.scale, scale);
    debug_assert!(!prepared.item_labels.is_empty());
    match prepared.layout {
        LabelLayout::Wedges => draw_wedge_labels(
            canvas,
            width,
            height,
            scale,
            origin,
            selected,
            &prepared.item_labels,
        ),
        LabelLayout::Callout => {
            let label = selected
                .and_then(|index| prepared.item_labels.get(index))
                .or_else(|| prepared.ring_label.get(0))
                .ok_or(LabelRendererError::InvalidLabels)?;
            draw_callout_label(canvas, width, height, scale, origin, label)
        }
    }?;
    if !prepared.path.is_empty() {
        let label = prepared
            .breadcrumb_label
            .get(0)
            .ok_or(LabelRendererError::InvalidLabels)?;
        draw_breadcrumb_label(canvas, width, height, scale, origin, label)?;
    }
    Ok(())
}

pub(super) fn draw_wedge_labels(
    canvas: &mut [u8],
    width: i32,
    height: i32,
    scale: i32,
    origin: Point,
    selected: Option<usize>,
    labels: &PreparedLabels,
) -> Result<(), LabelRendererError> {
    let item_count = labels.len();
    let item_count_f64 =
        f64::from(u32::try_from(item_count).map_err(|_| LabelRendererError::InvalidLabels)?);
    for index in 0..item_count {
        let label = labels.get(index).ok_or(LabelRendererError::InvalidLabels)?;
        let index_f64 =
            f64::from(u32::try_from(index).map_err(|_| LabelRendererError::InvalidLabels)?);
        let angle = TAU * index_f64 / item_count_f64;
        let center = Point::new(
            origin.x + angle.cos() * WEDGE_LABEL_RADIUS,
            origin.y + angle.sin() * WEDGE_LABEL_RADIUS,
        );
        let (x, y) = centered_label_origin(center, scale, label)?;
        if selected == Some(index) {
            blend_mask_bgra(canvas, width, height, x, y, label, [10, 18, 34, 255])?;
        } else {
            blend_mask_bgra(
                canvas,
                width,
                height,
                x,
                y.saturating_add(scale.max(1)),
                label,
                [0, 0, 0, 170],
            )?;
            blend_mask_bgra(canvas, width, height, x, y, label, [236, 241, 252, 245])?;
        }
    }
    Ok(())
}

pub(super) fn draw_callout_label(
    canvas: &mut [u8],
    width: i32,
    height: i32,
    scale: i32,
    origin: Point,
    label: &PreparedLabel,
) -> Result<(), LabelRendererError> {
    let scale = scale.max(1);
    let label_width = i32::try_from(label.width()).map_err(|_| LabelRendererError::InvalidMask)?;
    let label_height =
        i32::try_from(label.height()).map_err(|_| LabelRendererError::InvalidMask)?;
    let padding_x = 8_i32.saturating_mul(scale);
    let padding_y = 5_i32.saturating_mul(scale);
    let capsule_width = label_width
        .saturating_add(padding_x.saturating_mul(2))
        .max(40_i32.saturating_mul(scale));
    let capsule_height = label_height
        .saturating_add(padding_y.saturating_mul(2))
        .max(24_i32.saturating_mul(scale));
    let center_x = logical_to_physical(origin.x, scale)?;
    let center_y = logical_to_physical(origin.y, scale)?;
    let capsule_x = center_x.saturating_sub(capsule_width / 2);
    let capsule_y = center_y.saturating_sub(capsule_height / 2);
    draw_rounded_capsule(
        canvas,
        width,
        height,
        capsule_x,
        capsule_y,
        capsule_width,
        capsule_height,
        8_i32.saturating_mul(scale),
    )?;
    let text_x = center_x.saturating_sub(label_width / 2);
    let text_y = center_y.saturating_sub(label_height / 2);
    blend_mask_bgra(
        canvas,
        width,
        height,
        text_x,
        text_y,
        label,
        [242, 246, 255, 255],
    )
}

pub(super) fn draw_breadcrumb_label(
    canvas: &mut [u8],
    width: i32,
    height: i32,
    scale: i32,
    origin: Point,
    label: &PreparedLabel,
) -> Result<(), LabelRendererError> {
    let center = Point::new(origin.x + 3.0, origin.y);
    let (x, y) = centered_label_origin(center, scale, label)?;
    blend_mask_bgra(canvas, width, height, x, y, label, [220, 230, 248, 245])
}

pub(super) fn centered_label_origin(
    center: Point,
    scale: i32,
    label: &PreparedLabel,
) -> Result<(i32, i32), LabelRendererError> {
    let width = i32::try_from(label.width()).map_err(|_| LabelRendererError::InvalidMask)?;
    let height = i32::try_from(label.height()).map_err(|_| LabelRendererError::InvalidMask)?;
    Ok((
        logical_to_physical(center.x, scale)?.saturating_sub(width / 2),
        logical_to_physical(center.y, scale)?.saturating_sub(height / 2),
    ))
}

#[allow(clippy::too_many_arguments)]
pub(super) fn draw_rounded_capsule(
    canvas: &mut [u8],
    canvas_width: i32,
    canvas_height: i32,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
    radius: i32,
) -> Result<(), LabelRendererError> {
    let stride = usize::try_from(canvas_width)
        .ok()
        .filter(|value| *value > 0)
        .ok_or(LabelRendererError::InvalidCanvas)?;
    let canvas_height = usize::try_from(canvas_height)
        .ok()
        .filter(|value| *value > 0)
        .ok_or(LabelRendererError::InvalidCanvas)?;
    let required = stride
        .checked_mul(canvas_height)
        .and_then(|pixels| pixels.checked_mul(BYTES_PER_PIXEL as usize))
        .ok_or(LabelRendererError::InvalidCanvas)?;
    if canvas.len() < required || width <= 0 || height <= 0 {
        return Err(LabelRendererError::InvalidCanvas);
    }

    let left = x.max(0);
    let top = y.max(0);
    let right = x.saturating_add(width).min(canvas_width);
    let bottom = y
        .saturating_add(height)
        .min(i32::try_from(canvas_height).map_err(|_| LabelRendererError::InvalidCanvas)?);
    let radius = radius.max(0).min(width / 2).min(height / 2);
    let inner_left = x.saturating_add(radius);
    let inner_right = x.saturating_add(width).saturating_sub(radius);
    let inner_top = y.saturating_add(radius);
    let inner_bottom = y.saturating_add(height).saturating_sub(radius);
    let color = premultiplied_bgra(13, 18, 30, 255);
    for destination_y in top..bottom {
        for destination_x in left..right {
            let inside = (inner_left..inner_right).contains(&destination_x)
                || (inner_top..inner_bottom).contains(&destination_y)
                || inside_rounded_corner(destination_x, destination_y, x, y, width, height, radius);
            if inside {
                let index = usize::try_from(destination_y)
                    .ok()
                    .and_then(|row| row.checked_mul(stride))
                    .and_then(|row| {
                        usize::try_from(destination_x)
                            .ok()
                            .and_then(|column| row.checked_add(column))
                    })
                    .and_then(|pixel| pixel.checked_mul(BYTES_PER_PIXEL as usize))
                    .ok_or(LabelRendererError::InvalidCanvas)?;
                canvas[index..index + BYTES_PER_PIXEL as usize].copy_from_slice(&color);
            }
        }
    }
    Ok(())
}

pub(super) fn inside_rounded_corner(
    pixel_x: i32,
    pixel_y: i32,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
    radius: i32,
) -> bool {
    if radius == 0 {
        return true;
    }
    let center_x = if pixel_x < x.saturating_add(radius) {
        x.saturating_add(radius)
    } else {
        x.saturating_add(width).saturating_sub(radius)
    };
    let center_y = if pixel_y < y.saturating_add(radius) {
        y.saturating_add(radius)
    } else {
        y.saturating_add(height).saturating_sub(radius)
    };
    let dx = i64::from(pixel_x) - i64::from(center_x);
    let dy = i64::from(pixel_y) - i64::from(center_y);
    dx.saturating_mul(dx) + dy.saturating_mul(dy)
        <= i64::from(radius).saturating_mul(i64::from(radius))
}

#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss
)]
pub(super) fn draw_radial_menu(
    canvas: &mut [u8],
    width: i32,
    height: i32,
    scale: i32,
    scene: RadialScene,
) -> DamageRect {
    let width = width as usize;
    let height = height as usize;
    let scale = f64::from(scale.max(1));
    let origin_x = scene.origin.x * scale;
    let origin_y = scene.origin.y * scale;
    let inner = INNER_RADIUS * scale;
    let outer = OUTER_RADIUS * scale;
    let center_radius = scene.dead_zone_px * scale;
    let outline = 2.0 * scale;
    let sector_width = TAU / scene.item_count as f64;
    let min_x = ((origin_x - outer - outline).floor().max(0.0) as usize).min(width);
    let max_x = ((origin_x + outer + outline).ceil().max(0.0) as usize).min(width);
    let min_y = ((origin_y - outer - outline).floor().max(0.0) as usize).min(height);
    let max_y = ((origin_y + outer + outline).ceil().max(0.0) as usize).min(height);

    for y in min_y..max_y {
        for x in min_x..max_x {
            let dx = x as f64 + 0.5 - origin_x;
            let dy = y as f64 + 0.5 - origin_y;
            let radius = dx.hypot(dy);
            let mut pixel = if radius <= center_radius {
                premultiplied_bgra(18, 22, 32, 190)
            } else if radius >= inner && radius <= outer {
                let angle = dy.atan2(dx).rem_euclid(TAU);
                let sector = nominal_sector(angle, scene.item_count);
                let center = sector as f64 * sector_width;
                if angular_distance(angle, center) > sector_width / 2.0 - SECTOR_GAP_RADIANS {
                    [0, 0, 0, 0]
                } else if radius <= inner + outline || radius >= outer - outline {
                    if scene.selected == Some(sector) {
                        premultiplied_bgra(210, 228, 255, 255)
                    } else {
                        premultiplied_bgra(96, 108, 132, 235)
                    }
                } else if scene.selected == Some(sector) {
                    premultiplied_bgra(104, 158, 246, 245)
                } else {
                    premultiplied_bgra(28, 34, 50, 218)
                }
            } else {
                [0, 0, 0, 0]
            };
            if radius >= inner && radius <= outer {
                let angle = dy.atan2(dx).rem_euclid(TAU);
                let sector = nominal_sector(angle, scene.item_count);
                let center = sector as f64 * sector_width;
                let logical_radius = radius / scale;
                if scene.branch_mask & (1_u32 << sector) != 0
                    && branch_marker_hit(logical_radius, angular_distance(angle, center))
                {
                    pixel = if scene.selected == Some(sector) {
                        premultiplied_bgra(15, 28, 52, 255)
                    } else {
                        premultiplied_bgra(205, 220, 246, 245)
                    };
                }
            } else if scene.depth > 0 && back_chevron_hit(dx / scale, dy / scale) {
                pixel = premultiplied_bgra(142, 176, 232, 245);
            }
            let offset = (y * width + x) * BYTES_PER_PIXEL as usize;
            canvas[offset..offset + BYTES_PER_PIXEL as usize].copy_from_slice(&pixel);
        }
    }
    DamageRect {
        x: i32::try_from(min_x).expect("damage x fits the buffer width"),
        y: i32::try_from(min_y).expect("damage y fits the buffer height"),
        width: i32::try_from(max_x - min_x).expect("damage width fits the buffer width"),
        height: i32::try_from(max_y - min_y).expect("damage height fits the buffer height"),
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn draw_branch_affordances(
    canvas: &mut [u8],
    width: i32,
    height: i32,
    scale: i32,
    origin: Point,
    selected: Option<usize>,
    mask: u32,
    item_count: usize,
) {
    let Some(layout) = canvas_layout(canvas, width, height) else {
        return;
    };
    if mask == 0 || item_count == 0 {
        return;
    }
    let scale = scale.max(1);
    let physical_scale = f64::from(scale);
    let item_count_u32 = u32::try_from(item_count).expect("validated item count fits u32");
    let marker_half_extent = 8_i32.saturating_mul(scale);
    for index in 0..item_count {
        if mask & (1_u32 << index) == 0 {
            continue;
        }
        let index_u32 = u32::try_from(index).expect("validated item index fits u32");
        let center_angle = TAU * f64::from(index_u32) / f64::from(item_count_u32);
        let anchor = Point::new(
            origin.x + center_angle.cos() * 104.0,
            origin.y + center_angle.sin() * 104.0,
        );
        let Some(anchor_x) = logical_to_physical(anchor.x, scale).ok() else {
            continue;
        };
        let Some(anchor_y) = logical_to_physical(anchor.y, scale).ok() else {
            continue;
        };
        let left = anchor_x.saturating_sub(marker_half_extent).max(0);
        let top = anchor_y.saturating_sub(marker_half_extent).max(0);
        let right = anchor_x
            .saturating_add(marker_half_extent)
            .min(i32::try_from(layout.width).unwrap_or(i32::MAX));
        let bottom = anchor_y
            .saturating_add(marker_half_extent)
            .min(i32::try_from(layout.height).unwrap_or(i32::MAX));
        let color = if selected == Some(index) {
            premultiplied_bgra(15, 28, 52, 255)
        } else {
            premultiplied_bgra(205, 220, 246, 245)
        };
        for y in top..bottom {
            for x in left..right {
                let dx = (f64::from(x) + 0.5) / physical_scale - origin.x;
                let dy = (f64::from(y) + 0.5) / physical_scale - origin.y;
                let radius = dx.hypot(dy);
                let angle = dy.atan2(dx).rem_euclid(TAU);
                if !branch_marker_hit(radius, angular_distance(angle, center_angle)) {
                    continue;
                }
                let Some(pixel) = usize::try_from(y)
                    .ok()
                    .and_then(|row| row.checked_mul(layout.width))
                    .and_then(|row| {
                        usize::try_from(x)
                            .ok()
                            .and_then(|column| row.checked_add(column))
                    })
                    .and_then(|pixel| pixel.checked_mul(BYTES_PER_PIXEL as usize))
                else {
                    continue;
                };
                canvas[pixel..pixel + BYTES_PER_PIXEL as usize].copy_from_slice(&color);
            }
        }
    }
}

pub(super) fn branch_marker_hit(radius: f64, angular_offset: f64) -> bool {
    if !(99.0..=109.0).contains(&radius) {
        return false;
    }
    let progress = (radius - 99.0) / 10.0;
    angular_offset <= 0.012 + progress * 0.032
}

pub(super) fn back_chevron_hit(dx: f64, dy: f64) -> bool {
    (-18.0..=-13.0).contains(&dx) && dy.abs() <= 5.0 && (dy.abs() - (dx + 18.0)).abs() <= 1.2
}

#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss
)]
pub(super) fn nominal_sector(angle: f64, item_count: usize) -> usize {
    let width = TAU / item_count as f64;
    (((angle + width / 2.0).rem_euclid(TAU) / width).floor() as usize).min(item_count - 1)
}

pub(super) fn angular_distance(left: f64, right: f64) -> f64 {
    let raw = (left - right).abs().rem_euclid(TAU);
    raw.min(TAU - raw)
}

pub(super) fn premultiplied_bgra(red: u8, green: u8, blue: u8, alpha: u8) -> [u8; 4] {
    let premultiply = |channel: u8| {
        let value = u16::from(channel) * u16::from(alpha) + 127;
        u8::try_from(value / 255).expect("premultiplied channel stays in u8 range")
    };
    [
        premultiply(blue),
        premultiply(green),
        premultiply(red),
        alpha,
    ]
}
