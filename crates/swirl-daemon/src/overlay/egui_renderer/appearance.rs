//! Theme-aware drawing; all positions come from the shared navigation layout.
#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss
)]

use super::gradient::{Fill, rectangle};
use super::label_fades::VisibleLabel;
use super::{NodePose, RadialScene, RingTextures, Theme, center, polar};
use crate::overlay::FileLabels;
use crate::theme::{Labels, Preset};
use egui::{Color32, Painter, Pos2, Rect, Shape, Stroke, TextureHandle, Vec2, pos2, vec2};
use std::f32::consts::{PI, TAU};
use std::time::Instant;

mod connector;

struct CenterLabel<'a> {
    texture: &'a TextureHandle,
    text_rect: Rect,
    capsule: Rect,
    tint: Color32,
}

pub(super) struct Frame<'a> {
    pub(super) scene: RadialScene,
    pub(super) density: f32,
    pub(super) theme: &'a Theme,
    pub(super) textures: &'a RingTextures,
    pub(super) pending_icons: &'a [bool],
    pub(super) nodes: &'a [NodePose],
    pub(super) parents: &'a [NodePose],
    pub(super) angles: &'a [f64],
    pub(super) center_radius: f32,
    pub(super) center_hovered: bool,
}

impl Frame<'_> {
    fn show_action(&self) -> bool {
        self.textures
            .menu
            .menu
            .center_at(&self.textures.path)
            .is_some()
            && (self.scene.selected.is_none()
                || (self.theme.labels != Labels::Center
                    && matches!(self.textures.file_labels, FileLabels::None)))
    }

    fn inside_caption(&self) -> bool {
        self.center_radius >= 36.0
            && (self.theme.labels == Labels::Center
                || matches!(self.textures.file_labels, FileLabels::Action(_)))
    }

    pub(super) fn paint(&self, painter: &Painter, label_time: Option<Instant>) -> bool {
        self.textures.text.borrow_mut().begin_frame(self.density);
        let theme = self.theme;
        let colors = &theme.colors;
        let placement = self.layout_external_labels();
        let (labels, labels_moving) = self
            .textures
            .label_fades
            .borrow_mut()
            .update(label_time, self.nodes, &placement);
        let center_labels = self.layout_center_labels();
        let connector_gaps = self.connector_gaps(&labels, &center_labels);
        if colors.background.a() > 0 || self.textures.brushes.background.is_some() {
            rectangle(
                painter,
                painter.clip_rect(),
                0.0,
                colors.background,
                self.textures.brushes.background.as_ref(),
            );
        }
        // Let items cover any outgoing text they have just collided with.
        self.paint_external_labels(painter, &labels, &placement, false);
        self.paint_parents(painter, &connector_gaps);
        let origin = center(self.scene);
        self.paint_spokes(painter, &connector_gaps);
        self.paint_center(painter, origin);
        for (index, node) in self.nodes.iter().enumerate() {
            self.paint_item(painter, index, *node);
        }
        for (index, node) in self.nodes.iter().enumerate() {
            if self.pending_icons.get(index) != Some(&true) {
                self.paint_icon(painter, index, *node);
            }
            self.paint_branch(painter, index, *node);
        }
        self.paint_external_labels(painter, &labels, &placement, true);
        if theme.preset == Preset::Clean
            && let Some(index) = self.scene.selected
        {
            let node = self.nodes[index];
            let size = self.icon_size(index, node);
            let icon = Rect::from_center_size(node.center, vec2(size, size));
            let bounds = labels
                .get(index)
                .and_then(Option::as_ref)
                .map_or(icon, |label| icon.union(label.bounds));
            let y = bounds.bottom() + 5.0;
            painter.line_segment(
                [
                    pos2(bounds.center().x - 7.0, y),
                    pos2(bounds.center().x + 7.0, y),
                ],
                Stroke::new(2.0, colors.selected_border),
            );
        }
        self.paint_center_labels(painter, center_labels);
        labels_moving
    }

    fn paint_center(&self, painter: &Painter, origin: Pos2) {
        let theme = self.theme;
        let colors = &theme.colors;
        let action = self.show_action();
        let highlighted = action && self.center_hovered;
        button(
            painter,
            theme.preset,
            origin,
            self.center_radius,
            colors.center,
            self.textures
                .brushes
                .center
                .as_ref()
                .map(|brush| brush.at_rotation(0.0)),
            Stroke::new(
                if highlighted || theme.preset == Preset::Classic {
                    2.0
                } else {
                    theme.border_width
                },
                if highlighted {
                    colors.selected_border
                } else {
                    colors.center_border
                },
            ),
        );
        if action {
            let inside = self.inside_caption();
            let size = theme
                .icon_size
                .min(self.center_radius * if inside { 0.58 } else { 1.15 });
            let pos = if inside {
                origin - vec2(0.0, self.center_radius * 0.36)
            } else {
                origin
            };
            let rect = Rect::from_center_size(pos, Vec2::splat(size));
            let tint = if highlighted {
                colors.selected_icon
            } else {
                colors.icon
            };
            if let Some(icon) = &self.textures.center_icon {
                image(
                    painter,
                    &icon.texture,
                    rect,
                    if icon.tintable {
                        tint
                    } else {
                        Color32::from_white_alpha(tint.a())
                    },
                );
            } else {
                painter.circle_filled(pos, size * 0.23, tint);
                painter.circle_stroke(pos, size * 0.44, Stroke::new(1.5, tint));
            }
            if highlighted && theme.preset == Preset::Clean {
                painter.line_segment(
                    [rect.left_bottom(), rect.right_bottom()],
                    Stroke::new(2.0, colors.selected_border),
                );
            }
        } else if theme.labels != Labels::Center {
            painter.circle_filled(origin, 2.0, colors.text);
        }
    }

    fn connector_gaps(
        &self,
        labels: &[Option<VisibleLabel>],
        center_labels: &[Option<CenterLabel<'_>>; 2],
    ) -> Vec<Rect> {
        if !self.theme.connections {
            return Vec::new();
        }
        let capsule_visible = self
            .theme
            .gradients
            .center
            .as_ref()
            .map_or(self.theme.colors.center.a() > 0, |gradient| {
                gradient.from.a() > 0 || gradient.to.a() > 0
            });
        labels
            .iter()
            .enumerate()
            .filter(|(index, _)| self.label_color(*index).a() > 0)
            .filter_map(|(_, label)| label.as_ref().map(|label| label.bounds))
            .chain(center_labels.iter().flatten().filter_map(|label| {
                if capsule_visible {
                    Some(label.capsule)
                } else {
                    (label.tint.a() > 0).then_some(label.text_rect)
                }
            }))
            .collect()
    }

    fn paint_spokes(&self, painter: &Painter, connector_gaps: &[Rect]) {
        if !self.theme.connections {
            return;
        }
        let origin = center(self.scene);
        let colors = &self.theme.colors;
        for (index, node) in self.nodes.iter().enumerate() {
            let stroke = if self.scene.selected == Some(index) {
                Stroke::new(3.0, colors.selected_border)
            } else {
                Stroke::new(1.0, colors.border)
            };
            connector::paint_connector(painter, [origin, node.center], stroke, connector_gaps);
        }
    }

    fn paint_parents(&self, painter: &Painter, connector_gaps: &[Rect]) {
        let theme = self.theme;
        if theme.connections {
            let stroke = Stroke::new(3.0, theme.colors.connector);
            for pair in self.parents.windows(2) {
                connector::paint_connector(
                    painter,
                    [pair[0].center, pair[1].center],
                    stroke,
                    connector_gaps,
                );
            }
            if let Some(parent) = self.parents.last() {
                connector::paint_connector(
                    painter,
                    [parent.center, center(self.scene)],
                    stroke,
                    connector_gaps,
                );
            }
        }
        for pose in self.parents {
            button(
                painter,
                theme.preset,
                pose.center,
                pose.radius,
                theme.colors.item,
                self.textures
                    .brushes
                    .item
                    .as_ref()
                    .map(|brush| brush.at_rotation((pose.center - center(self.scene)).angle())),
                Stroke::new(theme.border_width.max(1.5), theme.colors.center_border),
            );
            let scale = pose.radius / 32.0;
            for y in [-10.0, 10.0] {
                painter.line_segment(
                    [
                        pose.center + vec2(6.0, y) * scale,
                        pose.center + vec2(-6.0, 0.0) * scale,
                    ],
                    Stroke::new(2.5, theme.colors.text),
                );
            }
        }
    }

    fn paint_item(&self, painter: &Painter, index: usize, pose: NodePose) {
        let theme = self.theme;
        let selected = self.scene.selected == Some(index);
        let fill = if selected {
            theme.colors.selected_item
        } else {
            theme.colors.item
        };
        let delta = pose.center - center(self.scene);
        let rotation = if delta.length_sq() > f32::EPSILON {
            delta.angle()
        } else {
            self.angles[index] as f32
        };
        let brush = if selected {
            self.textures.brushes.selected_item.as_ref()
        } else {
            self.textures.brushes.item.as_ref()
        }
        .map(|brush| brush.at_rotation(rotation));
        let stroke = Stroke::new(
            if selected {
                theme.selected_border_width
            } else {
                theme.border_width
            },
            if selected {
                theme.colors.selected_border
            } else {
                theme.colors.border
            },
        );
        if matches!(theme.preset, Preset::Donut | Preset::Pie) {
            let arc = self.arc(index, pose);
            if theme.shadows {
                arc.translated(vec2(0.0, 2.0)).paint(
                    painter,
                    theme.colors.shadow,
                    Stroke::NONE,
                    None,
                );
            }
            arc.paint(painter, fill, stroke, brush);
        } else {
            if theme.shadows && theme.preset != Preset::Clean {
                button(
                    painter,
                    theme.preset,
                    pose.center + vec2(0.0, 2.0),
                    pose.radius + 3.0,
                    theme.colors.shadow,
                    None,
                    Stroke::NONE,
                );
            }
            button(
                painter,
                theme.preset,
                pose.center,
                pose.radius,
                fill,
                brush,
                stroke,
            );
        }
    }

    fn item_bounds(&self, index: usize, pose: NodePose) -> Rect {
        match self.theme.preset {
            Preset::Clean | Preset::Pie => self.icon_rect(index, pose),
            Preset::Donut => self.arc(index, pose).bounds(),
            Preset::Hex => {
                Rect::from_center_size(pose.center, vec2(2.0, 3.0_f32.sqrt()) * pose.radius)
            }
            Preset::Classic | Preset::Round => {
                Rect::from_center_size(pose.center, Vec2::splat(2.0 * pose.radius))
            }
        }
    }

    fn arc(&self, index: usize, pose: NodePose) -> ArcSegment {
        item_arc(
            self.scene,
            self.theme,
            self.angles,
            index,
            pose,
            self.center_radius,
        )
    }

    fn icon_size(&self, index: usize, pose: NodePose) -> f32 {
        if self.theme.labels == Labels::Side {
            let height = self.textures.item_labels[index]
                .as_ref()
                .map_or(self.theme.label_size, |label| {
                    label.size_vec2().y / self.textures.scale as f32
                });
            self.theme.icon_size * (height / self.theme.label_size).min(1.0)
        } else {
            self.theme.icon_size * pose.radius / self.theme.item_radius
        }
    }

    fn icon_rect(&self, index: usize, pose: NodePose) -> Rect {
        let mut size = self.icon_size(index, pose);
        if matches!(self.theme.preset, Preset::Pie | Preset::Donut) {
            let arc = self.arc(index, pose);
            let center = arc.content_center();
            for _ in 0..40 {
                let rect = Rect::from_center_size(center, Vec2::splat(size));
                if arc.contains_rect(rect, 4.0) {
                    return rect;
                }
                size *= 0.9;
            }
            Rect::from_center_size(center, Vec2::splat(size))
        } else {
            Rect::from_center_size(pose.center, Vec2::splat(size))
        }
    }

    fn paint_icon(&self, painter: &Painter, index: usize, pose: NodePose) {
        let rect = self.icon_rect(index, pose);
        let selected = self.scene.selected == Some(index);
        let tint = if selected {
            self.theme.colors.selected_icon
        } else {
            self.theme.colors.icon
        };
        if let Some(icon) = &self.textures.item_icons[index] {
            image(
                painter,
                &icon.texture,
                rect,
                if icon.tintable {
                    tint
                } else {
                    Color32::from_white_alpha(tint.a())
                },
            );
        } else {
            // Existing fallback for items without an icon; no font/platform dependency.
            for y in [3.0, 12.0] {
                for x in [3.0, 12.0] {
                    let unit = rect.width() / 20.0;
                    painter.rect_filled(
                        Rect::from_min_size(rect.min + vec2(x, y) * unit, vec2(5.0, 5.0) * unit),
                        0.0,
                        tint,
                    );
                }
            }
        }
    }

    fn paint_label(&self, painter: &Painter, texture: &TextureHandle, rect: Rect, tint: Color32) {
        self.textures
            .text
            .borrow_mut()
            .paint(painter, texture, rect, tint);
    }

    fn layout_external_labels(&self) -> Vec<Option<Rect>> {
        let theme = self.theme;
        if !matches!(theme.labels, Labels::Below | Labels::Side) {
            return Vec::new();
        }
        let bounds: Vec<_> = self
            .nodes
            .iter()
            .enumerate()
            .map(|(index, node)| self.item_bounds(index, *node))
            .collect();
        let mut placed = vec![None; self.nodes.len()];
        // Give the selected label first choice. In crowded rings, omit names
        // which would obscure another item; keep the selected name readable.
        let indices = self
            .scene
            .selected
            .into_iter()
            .chain((0..self.nodes.len()).filter(|i| Some(*i) != self.scene.selected));
        for index in indices {
            let Some(texture) = self.textures.item_labels[index].as_ref() else {
                continue;
            };
            let node = self.nodes[index];
            let size = texture.size_vec2() / self.textures.scale as f32;
            let selected = self.scene.selected == Some(index);
            if theme.preset == Preset::Pie
                || (theme.preset == Preset::Donut && theme.labels == Labels::Below)
            {
                let arc = self.arc(index, node);
                let icon = self.icon_rect(index, node);
                placed[index] = arc.fit_caption(
                    icon,
                    size,
                    theme.labels,
                    theme.label_gap,
                    theme.preset == Preset::Pie,
                );
                continue;
            }
            let position = external_label_center(
                theme.labels,
                self.icon_rect(index, node).center(),
                center(self.scene),
                bounds[index],
                size,
                theme.label_gap,
            );
            let mut rect = label_rect(position, texture, self.textures.scale);
            if theme.preset == Preset::Donut {
                placed[index] = self.donut_side_caption_rect(rect, &placed);
                continue;
            }
            let obstacles: Vec<_> = bounds
                .iter()
                .enumerate()
                .filter(|(i, _)| *i != index)
                .map(|(_, r)| *r)
                .chain(self.parents.iter().map(|parent| {
                    Rect::from_center_size(parent.center, vec2(2.0, 2.0) * parent.radius)
                }))
                .collect();
            if selected && theme.labels == Labels::Side {
                for _ in 0..=obstacles.len() {
                    let Some(obstacle) = obstacles
                        .iter()
                        .find(|obstacle| obstacle.expand(3.0).intersects(rect))
                    else {
                        break;
                    };
                    rect = move_side_label_outward(
                        node.center,
                        center(self.scene),
                        rect,
                        *obstacle,
                        theme.label_gap.max(4.0),
                    );
                }
            }
            // A neighboring item can sit entirely within a wide label gap.
            let below_gap =
                Rect::from_min_max(pos2(rect.left(), bounds[index].bottom()), rect.right_top());
            let blocked_by_item = obstacles.iter().any(|obstacle| {
                obstacle.expand(3.0).intersects(rect)
                    || (theme.labels == Labels::Below
                        && below_gap.intersect(*obstacle).is_positive())
            });
            if blocked_by_item
                || placed
                    .iter()
                    .flatten()
                    .any(|previous: &Rect| previous.expand(3.0).intersects(rect))
            {
                continue;
            }
            placed[index] = Some(rect);
        }
        placed
    }

    fn label_color(&self, index: usize) -> Color32 {
        if self.scene.selected == Some(index) {
            self.theme.colors.selected_text
        } else {
            self.theme.colors.text
        }
    }

    fn paint_external_labels(
        &self,
        painter: &Painter,
        labels: &[Option<VisibleLabel>],
        placements: &[Option<Rect>],
        placed: bool,
    ) {
        for (index, (label, placement)) in labels.iter().zip(placements).enumerate() {
            if placement.is_some() == placed
                && let (Some(label), Some(texture)) = (label, &self.textures.item_labels[index])
            {
                let tint = self.label_color(index);
                if tint.a() > 0 {
                    if matches!(self.textures.file_labels, FileLabels::Chooser) {
                        painter.rect_filled(
                            label.bounds.expand2(vec2(5.0, 3.0)),
                            6.0,
                            self.theme.colors.center.gamma_multiply(label.opacity),
                        );
                    }
                    self.paint_label(
                        painter,
                        texture,
                        label.bounds,
                        tint.gamma_multiply(label.opacity),
                    );
                }
            }
        }
    }

    fn donut_side_caption_rect(&self, rect: Rect, placed: &[Option<Rect>]) -> Option<Rect> {
        // Bounding boxes contain empty corners; collide with the actual slices.
        let blocked = |rect: Rect| {
            self.nodes
                .iter()
                .enumerate()
                .any(|(other, pose)| self.arc(other, *pose).intersects_rect(rect.expand(3.0)))
                || self.parents.iter().any(|parent| {
                    Rect::from_center_size(parent.center, Vec2::splat(parent.radius * 2.0))
                        .intersects(rect.expand(3.0))
                })
                || placed
                    .iter()
                    .flatten()
                    .any(|r: &Rect| r.expand(3.0).intersects(rect))
        };
        // Keep side captions level with their items while trying positions farther out.
        let direction = if rect.center().x < center(self.scene).x {
            -1.0
        } else {
            1.0
        };
        (0..=20)
            .map(|step| rect.translate(vec2(direction * step as f32 * 8.0, 0.0)))
            .find(|&candidate| !blocked(candidate))
    }

    fn layout_center_labels(&self) -> [Option<CenterLabel<'_>>; 2] {
        let show_center = match self.textures.file_labels {
            FileLabels::None => self.theme.labels == Labels::Center,
            FileLabels::Chooser => true,
            FileLabels::Action(_) => {
                self.theme.labels == Labels::Center || self.scene.selected.is_some()
            }
        };
        let action = self.show_action();
        let action_caption = action
            && (self.theme.labels != Labels::None
                || matches!(self.textures.file_labels, FileLabels::Action(_)));
        if !show_center && !action_caption {
            return [None, None];
        }
        let origin = center(self.scene);
        let textures = self.textures;
        let highlighted = if action {
            self.center_hovered
        } else {
            self.scene.selected.is_some()
        };
        let name = self
            .scene
            .selected
            .filter(|_| !action)
            .and_then(|i| textures.labels.get(i))
            .and_then(Option::as_ref)
            .or(textures.ring_label.as_ref())
            .map(|texture| {
                let mut text_rect = label_rect(origin, texture, textures.scale);
                if action {
                    let offset = if self.inside_caption() {
                        let scale = (self.center_radius * 0.76 / text_rect.height())
                            .min(self.center_radius * 1.78 / text_rect.width())
                            .min(1.0);
                        text_rect = Rect::from_center_size(origin, text_rect.size() * scale);
                        self.center_radius * 0.39
                    } else {
                        self.center_radius + text_rect.height() * 0.5 + 6.0
                    };
                    text_rect = text_rect.translate(vec2(0.0, offset));
                }
                CenterLabel {
                    texture,
                    text_rect,
                    capsule: text_rect.expand2(vec2(6.0, 4.0)),
                    tint: if highlighted {
                        self.theme.colors.selected_text
                    } else {
                        self.theme.colors.text
                    },
                }
            });
        let breadcrumb = textures
            .breadcrumb
            .as_ref()
            .filter(|_| !action && self.scene.depth > 0 && self.scene.selected.is_some())
            .map(|texture| {
                let text_rect = label_rect(
                    origin + vec2(0.0, self.center_radius + 13.0),
                    texture,
                    textures.scale,
                );
                CenterLabel {
                    texture,
                    text_rect,
                    capsule: text_rect.expand2(vec2(5.0, 3.0)),
                    tint: self.theme.colors.text,
                }
            });
        [name, breadcrumb]
    }

    fn paint_center_labels(&self, painter: &Painter, [name, breadcrumb]: [Option<CenterLabel>; 2]) {
        if let Some(label) = name {
            if !(self.show_action() && self.inside_caption()) {
                rectangle(
                    painter,
                    label.capsule,
                    7.0,
                    self.theme.colors.center,
                    self.textures.brushes.center.as_ref(),
                );
            }
            self.paint_label(painter, label.texture, label.text_rect, label.tint);
        }
        if let Some(label) = breadcrumb {
            rectangle(
                painter,
                label.capsule,
                6.0,
                self.theme.colors.center,
                self.textures.brushes.center.as_ref(),
            );
            image(painter, label.texture, label.text_rect, label.tint);
        }
    }

    fn paint_branch(&self, painter: &Painter, index: usize, pose: NodePose) {
        let count = super::menu_ring(&self.textures.menu, &self.textures.path)
            .and_then(|ring| ring.items.get(index))
            .map_or(0, |item| match item {
                swirl_core::menu::MenuItem::Branch { children, .. } => children.len(),
                swirl_core::menu::MenuItem::Leaf { .. } => 0,
            });
        if count == 0 {
            return;
        }
        let icon = self.icon_rect(index, pose);
        let columns = count.min(8);
        let rows = count.div_ceil(columns);
        let size = vec2(columns as f32 * 5.0, rows as f32 * 5.0);
        let mut bounds =
            Rect::from_center_size(pos2(icon.center().x, icon.top() - 4.0 - size.y / 2.0), size);
        if matches!(self.theme.preset, Preset::Pie | Preset::Donut) {
            let arc = self.arc(index, pose);
            for _ in 0..40 {
                if arc.contains_rect(bounds, 2.0) {
                    break;
                }
                let size = bounds.size() * 0.9;
                bounds = Rect::from_center_size(
                    pos2(icon.center().x, icon.top() - 2.0 - size.y / 2.0),
                    size,
                );
            }
        }
        let unit = bounds.width() / columns as f32;
        for child in 0..count {
            let row = child / columns;
            let row_count = (count - row * columns).min(columns);
            let position = pos2(
                bounds.center().x + (child % columns) as f32 * unit
                    - (row_count as f32 - 1.0) * unit / 2.0,
                bounds.top() + (row as f32 + 0.5) * unit,
            );
            let radius = unit * 0.33;
            let stroke = Stroke::new((unit * 0.14).max(0.4), self.theme.colors.icon);
            match self.theme.preset {
                Preset::Pie | Preset::Donut => ArcSegment {
                    origin: position,
                    start: -PI * 0.85,
                    end: -PI * 0.15,
                    inner: if self.theme.preset == Preset::Donut {
                        radius * 0.4
                    } else {
                        0.0
                    },
                    outer: radius,
                }
                .paint(painter, self.theme.colors.icon, Stroke::NONE, None),
                Preset::Clean => {
                    painter.rect_stroke(
                        Rect::from_center_size(position, vec2(2.0, 2.0) * radius),
                        0.0,
                        stroke,
                        egui::StrokeKind::Inside,
                    );
                }
                preset => button(
                    painter,
                    preset,
                    position,
                    radius,
                    self.theme.colors.item,
                    None,
                    stroke,
                ),
            }
        }
    }
}

pub(super) fn item_arc(
    scene: RadialScene,
    theme: &Theme,
    angles: &[f64],
    index: usize,
    pose: NodePose,
    center_radius: f32,
) -> ArcSegment {
    let radius =
        swirl_core::navigation::marking_ring_radius(scene.item_count, scene.parent.is_some())
            as f32;
    let (start, end) = if theme.preset == Preset::Pie {
        pie_sector_angles(angles, index, scene, radius)
    } else {
        sector_angles(angles, index, scene)
    };
    // Translate the whole slice with its icon during dragging and expansion.
    let origin =
        pose.center - vec2((angles[index] as f32).cos(), (angles[index] as f32).sin()) * radius;
    // Inside captions need radial room below an icon at the band midpoint.
    // Grow symmetrically so the icon position and angular selection stay fixed.
    let half_width = if theme.preset == Preset::Donut && theme.labels == Labels::Below {
        pose.radius.max(
            (theme.icon_size * 0.5 + theme.label_size * 2.0 + theme.label_gap + 4.0) * pose.radius
                / theme.item_radius,
        )
    } else {
        pose.radius
    };
    ArcSegment {
        origin,
        start,
        end,
        inner: if theme.preset == Preset::Pie {
            (center_radius + 4.0).max(scene.dead_zone_px as f32)
        } else {
            (radius - half_width).max(1.0)
        },
        outer: radius + half_width,
    }
}

fn button(
    painter: &Painter,
    preset: Preset,
    center: Pos2,
    radius: f32,
    fill: Color32,
    brush: Option<Fill<'_>>,
    stroke: Stroke,
) {
    if let Some(brush) = brush {
        let bounds = Rect::from_center_size(center, vec2(2.0, 2.0) * radius);
        match preset {
            Preset::Clean => {}
            Preset::Hex => {
                let vertices: Vec<_> = (0..6)
                    .map(|i| polar(center, i as f32 * TAU / 6.0, radius))
                    .collect();
                brush.paint(
                    painter,
                    Shape::convex_polygon(vertices.clone(), Color32::WHITE, Stroke::NONE),
                    bounds,
                );
                painter.add(Shape::closed_line(vertices, stroke));
            }
            _ => {
                brush.paint(
                    painter,
                    Shape::circle_filled(center, radius, Color32::WHITE),
                    bounds,
                );
                painter.circle_stroke(center, radius, stroke);
            }
        }
        return;
    }
    match preset {
        Preset::Hex => {
            let vertices = (0..6)
                .map(|i| polar(center, i as f32 * TAU / 6.0, radius))
                .collect();
            painter.add(Shape::convex_polygon(vertices, fill, stroke));
        }
        Preset::Clean => {}
        _ => {
            painter.circle_filled(center, radius, fill);
            painter.circle_stroke(center, radius, stroke);
        }
    }
}

fn image(painter: &Painter, texture: &TextureHandle, rect: Rect, tint: Color32) {
    painter.image(
        texture.id(),
        rect,
        Rect::from_min_max(Pos2::ZERO, pos2(1.0, 1.0)),
        tint,
    );
}

fn label_rect(origin: Pos2, texture: &TextureHandle, scale: i32) -> Rect {
    let scale = scale as f32;
    let size = texture.size_vec2();
    let min = pos2(
        ((origin.x * scale).round() - (size.x / 2.0).floor()) / scale,
        ((origin.y * scale).round() - (size.y / 2.0).floor()) / scale,
    );
    Rect::from_min_size(min, size / scale)
}

fn external_label_center(
    labels: Labels,
    node: Pos2,
    origin: Pos2,
    bounds: Rect,
    size: egui::Vec2,
    gap: f32,
) -> Pos2 {
    match labels {
        // Exactly vertical items use the right side, deterministically.
        Labels::Side if node.x < origin.x - 0.01 => {
            pos2(bounds.left() - gap - size.x / 2.0, node.y)
        }
        Labels::Side => pos2(bounds.right() + gap + size.x / 2.0, node.y),
        _ => pos2(node.x, bounds.bottom() + gap + size.y / 2.0),
    }
}

fn move_side_label_outward(node: Pos2, origin: Pos2, rect: Rect, obstacle: Rect, gap: f32) -> Rect {
    let dx = if node.x < origin.x - 0.01 {
        obstacle.left() - gap - rect.right()
    } else {
        obstacle.right() + gap - rect.left()
    };
    rect.translate(vec2(dx, 0.0))
}

fn sector_angles(angles: &[f64], index: usize, scene: RadialScene) -> (f32, f32) {
    let angle = angles[index];
    let parent = scene
        .parent
        .map(|p| (p.y - scene.origin.y).atan2(p.x - scene.origin.x));
    let others = angles
        .iter()
        .enumerate()
        .filter(|(i, _)| *i != index)
        .map(|(_, a)| *a)
        .chain(parent)
        .filter(|a| (a - angle).rem_euclid(std::f64::consts::TAU) > 1e-12);
    let mut before = std::f64::consts::TAU;
    let mut after = before;
    for other in others {
        before = before.min((angle - other).rem_euclid(std::f64::consts::TAU));
        after = after.min((other - angle).rem_euclid(std::f64::consts::TAU));
    }
    // Leave 24% of each angular cell empty, matching the separated reference slices.
    (
        (angle - before * 0.38) as f32,
        (angle + after * 0.38) as f32,
    )
}

fn pie_sector_angles(angles: &[f64], index: usize, scene: RadialScene, radius: f32) -> (f32, f32) {
    let cells = angles.len() + usize::from(scene.parent.is_some());
    let half = PI / cells.max(2) as f32;
    // A single item is capped at a semicircle. Otherwise use a small gap which
    // stays narrow in pixels instead of discarding a fixed share of the wheel.
    let gap = if cells == 1 {
        0.0
    } else {
        (3.0 / radius).min(half * 0.12)
    };
    let angle = angles[index] as f32;
    (angle - half + gap, angle + half - gap)
}

#[derive(Clone, Copy)]
pub(super) struct ArcSegment {
    origin: Pos2,
    start: f32,
    end: f32,
    inner: f32,
    outer: f32,
}

impl ArcSegment {
    pub(super) fn content_center(self) -> Pos2 {
        polar(
            self.origin,
            self.start.midpoint(self.end),
            self.inner.midpoint(self.outer),
        )
    }

    fn contains_rect(self, rect: Rect, padding: f32) -> bool {
        let rect = rect.expand(padding);
        let nearest = self.origin.clamp(rect.min, rect.max);
        nearest.distance(self.origin) >= self.inner
            && [
                rect.left_top(),
                rect.right_top(),
                rect.right_bottom(),
                rect.left_bottom(),
            ]
            .into_iter()
            .all(|point| self.contains(point))
    }

    fn fit_caption(
        self,
        icon: Rect,
        size: Vec2,
        labels: Labels,
        gap: f32,
        slide: bool,
    ) -> Option<Rect> {
        let mut size = size;
        for _ in 0..45 {
            let position = external_label_center(
                labels,
                icon.center(),
                self.origin,
                icon,
                size,
                gap.min(size.y / 2.0),
            );
            let rect = Rect::from_center_size(position, size);
            // Keep the caption beside/below its centered icon, but slide along
            // that baseline before shrinking. Diagonal borders otherwise make
            // even ordinary seven-item labels unnecessarily tiny.
            for step in 0..=if slide { 64 } else { 0 } {
                for sign in [-1.0, 1.0] {
                    let distance = step as f32 * 2.0 * sign;
                    let shift = if labels == Labels::Side {
                        vec2(0.0, distance)
                    } else {
                        vec2(distance, 0.0)
                    };
                    let candidate = rect.translate(shift);
                    if self.contains_rect(candidate, 3.0) {
                        return Some(candidate);
                    }
                }
            }
            size *= 0.9;
        }
        None
    }

    fn intersects_rect(self, rect: Rect) -> bool {
        if self.origin.clamp(rect.min, rect.max).distance(self.origin) > self.outer
            || [
                rect.left_top(),
                rect.right_top(),
                rect.right_bottom(),
                rect.left_bottom(),
            ]
            .into_iter()
            .all(|point| point.distance(self.origin) < self.inner)
        {
            return false;
        }
        if !self.bounds().intersects(rect) {
            return false;
        }
        if [
            rect.left_top(),
            rect.right_top(),
            rect.right_bottom(),
            rect.left_bottom(),
        ]
        .into_iter()
        .any(|point| self.contains(point))
        {
            return true;
        }
        let (inner, outer) = self.vertices();
        let outline: Vec<_> = outer.into_iter().chain(inner.into_iter().rev()).collect();
        (0..outline.len())
            .any(|i| segment_intersects_rect(outline[i], outline[(i + 1) % outline.len()], rect))
    }

    pub(super) fn contains(self, point: Pos2) -> bool {
        let offset = point - self.origin;
        let radius = offset.length();
        radius >= self.inner
            && radius <= self.outer
            && (offset.angle() - self.start).rem_euclid(TAU) <= self.end - self.start
    }

    fn translated(self, offset: egui::Vec2) -> Self {
        Self {
            origin: self.origin + offset,
            ..self
        }
    }

    fn vertices(self) -> (Vec<Pos2>, Vec<Pos2>) {
        let steps = ((self.end - self.start).abs() / (PI / 64.0))
            .ceil()
            .max(2.0) as usize;
        let points = |radius| {
            (0..=steps)
                .map(|i| {
                    polar(
                        self.origin,
                        self.start + (self.end - self.start) * i as f32 / steps as f32,
                        radius,
                    )
                })
                .collect()
        };
        (points(self.inner), points(self.outer))
    }

    fn bounds(self) -> Rect {
        let (inner, outer) = self.vertices();
        Rect::from_points(&[inner, outer].concat())
    }

    fn paint(self, painter: &Painter, fill: Color32, stroke: Stroke, brush: Option<Fill<'_>>) {
        let (inner, outer) = self.vertices();
        let mut mesh = egui::Mesh::default();
        let fill = if brush.is_some() {
            Color32::WHITE
        } else {
            fill
        };
        for (&a, &b) in inner.iter().zip(&outer) {
            mesh.colored_vertex(a, fill);
            mesh.colored_vertex(b, fill);
        }
        for i in 0..inner.len() as u32 - 1 {
            mesh.add_triangle(i * 2, i * 2 + 1, i * 2 + 2);
            mesh.add_triangle(i * 2 + 1, i * 2 + 3, i * 2 + 2);
        }
        if let Some(brush) = brush {
            brush.apply_to_slice(&mut mesh);
        }
        painter.add(Shape::mesh(mesh));
        let outline = outer.into_iter().chain(inner.into_iter().rev()).collect();
        painter.add(Shape::closed_line(outline, stroke));
    }
}

fn segment_intersects_rect(start: Pos2, end: Pos2, rect: Rect) -> bool {
    let direction = end - start;
    let (mut enter, mut leave) = (0.0_f32, 1.0_f32);
    for (origin, delta, low, high) in [
        (start.x, direction.x, rect.left(), rect.right()),
        (start.y, direction.y, rect.top(), rect.bottom()),
    ] {
        if delta.abs() <= f32::EPSILON {
            if origin < low || origin > high {
                return false;
            }
        } else {
            let a = (low - origin) / delta;
            let b = (high - origin) / delta;
            enter = enter.max(a.min(b));
            leave = leave.min(a.max(b));
            if enter > leave {
                return false;
            }
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use swirl_core::geometry::Point;

    #[test]
    fn pie_captions_fit_inside_rotated_slices() {
        for count in [1, 2, 3, 5, 7, 12] {
            for degrees in (0..360).step_by(15) {
                let angle = (degrees as f32).to_radians();
                let half = PI / count.max(2) as f32;
                let arc = ArcSegment {
                    origin: pos2(250.0, 250.0),
                    start: angle - half + 0.02,
                    end: angle + half - 0.02,
                    inner: 26.0,
                    outer: 164.0,
                };
                let icon = Rect::from_center_size(arc.content_center(), Vec2::splat(20.0));
                for placement in [Labels::Below, Labels::Side] {
                    let width = if count == 7 { 80.0 } else { 110.0 };
                    let rect = arc
                        .fit_caption(icon, vec2(width, 14.0), placement, 8.0, true)
                        .expect("caption fits without crossing the border");
                    assert!(arc.contains_rect(rect, 3.0));
                    assert!(!icon.intersects(rect));
                    if count <= 7 && placement == Labels::Below {
                        assert!(
                            rect.height() >= 8.0,
                            "normal menus must retain readable captions"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn donut_captions_stay_below_their_icons_inside_every_slice() {
        let angles: Vec<_> = [270.0_f64, 0.0, 90.0, 180.0, 225.0, 45.0, 135.0]
            .into_iter()
            .map(f64::to_radians)
            .collect();
        let scene = RadialScene {
            origin: Point::new(250.0, 250.0),
            item_count: angles.len(),
            selected: None,
            depth: 0,
            parent: None,
            branch_mask: 0,
            rotation: 0.0,
            dead_zone_px: 26.0,
        };
        for index in 0..angles.len() {
            let (start, end) = sector_angles(&angles, index, scene);
            let arc = ArcSegment {
                origin: pos2(250.0, 250.0),
                start,
                end,
                inner: 80.0,
                outer: 184.0,
            };
            let icon = Rect::from_center_size(arc.content_center(), Vec2::splat(28.0));
            let caption = arc
                .fit_caption(icon, vec2(80.0, 14.0), Labels::Below, 8.0, false)
                .expect("caption fits within the annulus");
            assert!(arc.contains_rect(caption, 3.0));
            assert!((caption.center().x - icon.center().x).abs() < 0.001);
            assert!(caption.top() >= icon.bottom());
            assert!(
                caption.height() >= 8.0,
                "caption at item {index} is too small: {caption:?}"
            );
        }
    }

    #[test]
    fn sector_midpoint_and_collision_follow_the_slice_not_its_bounding_box() {
        let arc = ArcSegment {
            origin: Pos2::ZERO,
            start: 0.2,
            end: 1.2,
            inner: 100.0,
            outer: 164.0,
        };
        let center = arc.content_center();
        assert!((center.distance(Pos2::ZERO) - 132.0).abs() < 0.001);
        assert!((center.to_vec2().angle() - 0.7).abs() < 0.001);
        assert!(arc.intersects_rect(Rect::from_center_size(center, Vec2::splat(8.0))));
        let empty_corner = Rect::from_center_size(pos2(45.0, 25.0), Vec2::splat(4.0));
        assert!(arc.bounds().intersects(empty_corner));
        assert!(!arc.intersects_rect(empty_corner));
    }

    #[test]
    fn outward_labels_are_level_and_below_labels_clear_the_entire_shape() {
        let origin = pos2(200.0, 200.0);
        for x in [100.0, 200.0, 300.0] {
            let node = pos2(x, 100.0);
            let bounds = Rect::from_center_size(node, vec2(64.0, 64.0));
            let size = vec2(80.0, 12.0);
            let outward = external_label_center(Labels::Side, node, origin, bounds, size, 8.0);
            assert_eq!(outward.y.to_bits(), node.y.to_bits());
            if x < origin.x {
                assert!(outward.x + 40.0 < bounds.left());
            } else {
                assert!(outward.x - 40.0 > bounds.right());
            }
            let below = external_label_center(Labels::Below, node, origin, bounds, size, 8.0);
            assert_eq!(below.x.to_bits(), node.x.to_bits());
            assert!(below.y - 6.0 > bounds.bottom());
        }
    }

    #[test]
    fn donut_sectors_use_nearest_angular_boundaries_and_reserve_the_parent_gap() {
        let scene = RadialScene {
            origin: Point::new(200.0, 200.0),
            item_count: 3,
            dead_zone_px: 26.0,
            selected: None,
            branch_mask: 0,
            depth: 1,
            parent: Some(Point::new(100.0, 200.0)),
            rotation: 0.0,
        };
        let angles = [0.0, 1.0, 5.0];
        let (start, end) = sector_angles(&angles, 1, scene);
        assert!(start > 0.5 && start < 1.0);
        assert!(end > 1.0 && end < 1.0_f32.midpoint(PI));
        let arc = ArcSegment {
            origin: pos2(0.0, 0.0),
            start,
            end,
            inner: 100.0,
            outer: 164.0,
        };
        for point in arc.vertices().0 {
            assert!((point.to_vec2().length() - 100.0).abs() < 0.001);
        }
        for point in arc.vertices().1 {
            assert!((point.to_vec2().length() - 164.0).abs() < 0.001);
        }
        let actual = arc.content_center().to_vec2().angle();
        assert!((actual - start.midpoint(end)).abs() < 0.001);
        assert!(
            (actual - angles[1] as f32).abs() > 0.1,
            "asymmetric sectors must not keep icons on the requested item angle"
        );
    }
}
