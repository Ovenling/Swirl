//! Radial menu presentation through egui. Semantic input remains in swirl-core.
#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss
)]

use super::{
    Arc, DamageRect, IconCatalog, MenuSnapshot, PreparedLabel, PreparedMenuLabels, RadialScene,
    menu_ring,
};
use crate::egui_shm::{PaintError, SoftwarePainter};
use crate::icon_catalog::{ICON_LOGICAL_SIZE_PX, MAX_ICON_SCALE, MIN_ICON_SCALE};
use crate::theme::Theme;
use egui::{Color32, ColorImage, Context, Pos2, Rect, TextureHandle, TextureOptions, pos2, vec2};
use swirl_core::geometry::Point;

mod appearance;
mod gradient;
mod label_fades;
mod resized_text;

const MAX_NODE_ZOOM: f32 = 1.15;

#[derive(Default)]
pub(super) struct EguiRenderer {
    // Glyphs use integer density, while the native Windows surface can use
    // fractional DPI. Paint in the same logical coordinates as navigation.
    #[cfg(windows)]
    pub(super) native_scale: Option<f32>,
    pub(super) static_preview: bool,
    context: Context,
    painter: SoftwarePainter,
    #[cfg(all(unix, feature = "experimental-gpu"))]
    gpu: Option<crate::egui_gpu::GpuPainter>,
    textures: Option<RingTextures>,
    parents: Vec<Point>,
    opened: Option<std::time::Instant>,
    pointer: Option<Point>,
    dragging: bool,
    poses: Vec<NodePose>,
    back_poses: Vec<NodePose>,
    center_pose: Option<NodePose>,
    last_frame: Option<std::time::Instant>,
    moving: bool,
}

pub(super) struct RingTextures {
    menu: Arc<MenuSnapshot>,
    icons: Arc<IconCatalog>,
    path: Vec<String>,
    scale: i32,
    icon_scale: i32,
    labels: Vec<Option<TextureHandle>>,
    file_labels: super::FileLabels,
    item_labels: Vec<Option<TextureHandle>>,
    ring_label: Option<TextureHandle>,
    breadcrumb: Option<TextureHandle>,
    item_icons: Vec<Option<IconTexture>>,
    center_icon: Option<IconTexture>,
    brushes: gradient::Brushes,
    text: std::cell::RefCell<resized_text::TextCache>,
    label_fades: std::cell::RefCell<label_fades::LabelFades>,
}

/// Submit the shared scene directly to the editor's egui painter.
/// The Wayland overlay continues to use its existing software painter.
#[allow(clippy::too_many_arguments)]
pub(super) fn paint_preview(
    painter: &egui::Painter,
    scene: RadialScene,
    prepared: &PreparedMenuLabels,
    icons: &Arc<IconCatalog>,
    cached: &mut Option<RingTextures>,
    labels_changed: bool,
    density: f32,
    pending_icon_ids: &std::collections::HashSet<String>,
) {
    let icon_scale = icon_texture_scale(prepared.menu.theme.icon_size, density);
    if labels_changed
        || cached.as_ref().is_none_or(|textures| {
            !Arc::ptr_eq(&textures.icons, icons)
                || textures.icon_scale != icon_scale
                || textures.menu.menu.id != prepared.menu.menu.id
                || textures.path != prepared.path
        })
    {
        *cached = Some(RingTextures::new(
            painter.ctx(),
            prepared,
            icons,
            icon_scale,
        ));
    }
    let ring = menu_ring(&prepared.menu, &prepared.path).expect("validated preview ring");
    let pending_icons: Vec<_> = if pending_icon_ids.is_empty() {
        Vec::new()
    } else {
        ring.items
            .iter()
            .map(|item| pending_icon_ids.contains(item.id()))
            .collect()
    };
    let angles = prepared
        .menu
        .menu
        .layout
        .angles(ring.items, scene.origin, scene.parent, 0.0);
    let theme = &prepared.menu.theme;
    let textures = cached.as_mut().expect("prepared textures");
    textures.menu = Arc::clone(&prepared.menu);
    textures.path.clone_from(&prepared.path);
    cached
        .as_mut()
        .expect("prepared textures")
        .brushes
        .update(painter.ctx(), &theme.gradients);
    let nodes = node_targets(scene, &angles, None, false, theme);
    let parents = scene
        .parent
        .into_iter()
        .map(|p| NodePose {
            center: pos2(p.x as f32, p.y as f32),
            radius: theme.item_radius,
        })
        .collect::<Vec<_>>();
    let labels_moving = appearance::Frame {
        scene,
        density,
        theme,
        textures: cached.as_ref().expect("prepared textures"),
        pending_icons: &pending_icons,
        nodes: &nodes,
        parents: &parents,
        angles: &angles,
        center_hovered: false,
        center_radius: theme.center_radius,
    }
    .paint(painter, (!cfg!(test)).then(std::time::Instant::now));
    if labels_moving {
        painter.ctx().request_repaint();
    }
}

struct IconTexture {
    texture: TextureHandle,
    tintable: bool,
}

impl EguiRenderer {
    pub(super) fn begin(&mut self) {
        self.parents.clear();
        self.back_poses.clear();
        self.center_pose = None;
        self.pointer = None;
        self.dragging = false;
        self.poses.clear();
        self.last_frame = None;
        self.moving = false;
        if let Some(textures) = &mut self.textures {
            *textures.label_fades.get_mut() = label_fades::LabelFades::default();
        }
        self.opened = Some(std::time::Instant::now());
    }
    pub(super) fn set_pointer(&mut self, pointer: Option<Point>, dragging: bool) {
        self.pointer = pointer;
        self.dragging = dragging;
    }
    pub(super) fn parent(&self) -> Option<Point> {
        self.parents.last().copied()
    }
    pub(super) fn set_parents(&mut self, parents: &[Point]) {
        // The Windows presenter supplies the path on every frame. Only a
        // transition should restart interpolation and reset the frame clock.
        if self.parents == parents {
            return;
        }
        if parents.len() < self.parents.len() {
            // The returning parent starts at its visible back-button position.
            self.center_pose = self
                .back_poses
                .get(parents.len())
                .copied()
                .or(self.center_pose);
        }
        self.parents.clear();
        self.parents.extend_from_slice(parents);
        self.pointer = None;
        self.poses.clear();
        self.last_frame = None;
    }
    pub(super) fn is_animating(&self) -> bool {
        !(cfg!(test) || self.static_preview)
            && (self.moving
                || self
                    .opened
                    .is_some_and(|time| time.elapsed().as_millis() < 150))
    }

    #[cfg(unix)]
    pub(super) fn sync_interaction(&mut self, source: &Self) {
        if self.opened != source.opened {
            self.begin();
            self.opened = source.opened;
        }
        if self.parents != source.parents {
            self.set_parents(&source.parents);
        }
        self.set_pointer(source.pointer, source.dragging);
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn draw(
        &mut self,
        canvas: &mut [u8],
        width: i32,
        height: i32,
        scale: i32,
        scene: RadialScene,
        prepared: &PreparedMenuLabels,
        icons: &Arc<IconCatalog>,
    ) -> Result<DamageRect, PaintError> {
        self.draw_viewport(
            canvas,
            width,
            height,
            scale,
            scene,
            prepared,
            icons,
            Point::new(0.0, 0.0),
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn draw_viewport(
        &mut self,
        canvas: &mut [u8],
        width: i32,
        height: i32,
        scale: i32,
        scene: RadialScene,
        prepared: &PreparedMenuLabels,
        icons: &Arc<IconCatalog>,
        viewport_origin: Point,
    ) -> Result<DamageRect, PaintError> {
        let width = usize::try_from(width).map_err(|_| PaintError::InvalidCanvas)?;
        let height = usize::try_from(height).map_err(|_| PaintError::InvalidCanvas)?;
        if scale < 1
            || canvas.len()
                != width
                    .checked_mul(height)
                    .and_then(|n| n.checked_mul(4))
                    .ok_or(PaintError::InvalidCanvas)?
        {
            return Err(PaintError::InvalidCanvas);
        }
        let frame = self.frame(
            [width, height],
            scale,
            scene,
            prepared,
            icons,
            viewport_origin,
        );
        self.paint_frame(canvas, frame, None)
    }

    fn use_gpu() -> bool {
        #[cfg(all(unix, feature = "experimental-gpu"))]
        return std::env::var("SWIRL_EXPERIMENTAL_GPU").is_ok_and(|value| value == "1");
        #[cfg(not(all(unix, feature = "experimental-gpu")))]
        false
    }

    /// An untouched secondary output is already transparent. Keep texture
    /// uploads and frees in sync for the first frame that crosses its edge.
    #[cfg(unix)]
    pub(super) fn skip_empty_frame(&mut self, frame: &Frame) -> Result<bool, PaintError> {
        if !frame.primitives.is_empty() || Self::use_gpu() {
            return Ok(false);
        }
        self.painter.remember(&frame.textures)?;
        Ok(true)
    }

    /// Pass the previous contents of this particular SHM slot when known.
    /// Other callers supply arbitrary canvases that need a full clear.
    pub(super) fn paint_frame(
        &mut self,
        canvas: &mut [u8],
        frame: Frame,
        previous: Option<DamageRect>,
    ) -> Result<DamageRect, PaintError> {
        let damage = if let Some(dirty) = previous {
            dirty.clear(canvas, frame.size[0] * 4);
            frame.damage()
        } else {
            #[cfg(unix)]
            canvas.fill(0);
            frame.full_damage()
        };
        let Frame {
            size: [width, height],
            viewport_origin,
            primitives,
            pixels_per_point,
            textures,
        } = frame;
        if Self::use_gpu() {
            #[cfg(all(unix, feature = "experimental-gpu"))]
            {
                if self.gpu.is_none() {
                    self.gpu = Some(crate::egui_gpu::GpuPainter::new()?);
                }
                self.gpu
                    .as_mut()
                    .expect("initialized GPU painter")
                    .paint_viewport(
                        canvas,
                        [width, height],
                        pixels_per_point,
                        &primitives,
                        &textures,
                        vec2(viewport_origin.x as f32, viewport_origin.y as f32),
                    )?;
            }
        } else if viewport_origin == Point::new(0.0, 0.0) {
            self.painter.paint(
                canvas,
                [width, height],
                pixels_per_point,
                &primitives,
                &textures,
            )?;
        } else {
            self.painter.paint_viewport(
                canvas,
                [width, height],
                pixels_per_point,
                &primitives,
                &textures,
                vec2(viewport_origin.x as f32, viewport_origin.y as f32),
            )?;
        }
        Ok(damage)
    }
    #[allow(clippy::too_many_lines)]
    pub(super) fn frame(
        &mut self,
        [width, height]: [usize; 2],
        scale: i32,
        scene: RadialScene,
        prepared: &PreparedMenuLabels,
        icons: &Arc<IconCatalog>,
        viewport_origin: Point,
    ) -> Frame {
        let icon_scale = icon_texture_scale(prepared.menu.theme.icon_size, scale as f32);
        if self.textures.as_ref().is_none_or(|textures| {
            !Arc::ptr_eq(&textures.menu, &prepared.menu)
                || !Arc::ptr_eq(&textures.icons, icons)
                || textures.path != prepared.path
                || textures.scale != scale
                || textures.icon_scale != icon_scale
        }) {
            self.textures = Some(RingTextures::new(
                &self.context,
                prepared,
                icons,
                icon_scale,
            ));
            self.poses.clear();
            self.last_frame = None;
            self.opened = Some(std::time::Instant::now());
            if scene.depth == 0 {
                self.parents.clear();
            }
        }
        let textures = self.textures.as_ref().expect("prepared ring textures");
        let scale_f = scale as f32;
        #[cfg(windows)]
        let scale_f = self.native_scale.unwrap_or(scale_f);
        let screen = Rect::from_min_size(
            pos2(viewport_origin.x as f32, viewport_origin.y as f32),
            vec2(width as f32 / scale_f, height as f32 / scale_f),
        );
        // Output scale is native density, not user zoom. The zoom API
        // rescales the previous screen rect and can clip a transition frame.
        let mut input = egui::RawInput {
            screen_rect: Some(screen),
            ..Default::default()
        };
        input
            .viewports
            .entry(egui::ViewportId::ROOT)
            .or_default()
            .native_pixels_per_point = Some(scale_f);
        let angles = prepared.menu.menu.layout.angles(
            menu_ring(&prepared.menu, &prepared.path)
                .expect("validated prepared path")
                .items,
            scene.origin,
            scene.parent,
            scene.rotation,
        );
        let theme = &prepared.menu.theme;
        let targets = node_targets(scene, &angles, self.pointer, self.dragging, theme);
        let now = std::time::Instant::now();
        let dt = self
            .last_frame
            .replace(now)
            .map_or(1.0 / 60.0, |previous| {
                now.duration_since(previous).as_secs_f32()
            })
            .min(0.05);
        if self.poses.len() != targets.len() {
            self.poses = targets
                .iter()
                .map(|target| NodePose {
                    center: self.center_pose.map_or(center(scene), |pose| pose.center),
                    radius: target.radius * 0.75,
                })
                .collect();
        }
        self.moving = false;
        for (index, (pose, target)) in self.poses.iter_mut().zip(&targets).enumerate() {
            if cfg!(test) || self.static_preview {
                *pose = *target;
            } else {
                *pose = advance_pose(*pose, *target, dt);
                // Dragged items follow the actual pointer without interpolation lag.
                if self.dragging && self.pointer.is_some() && scene.selected == Some(index) {
                    pose.center = target.center;
                }
                self.moving |= pose != target;
            }
        }
        let center_target = NodePose {
            center: center(scene),
            radius: if self.dragging && scene.selected.is_some() {
                theme.center_radius * (40.0 / 44.0)
            } else {
                theme.center_radius
            },
        };
        let current_center = self.center_pose.unwrap_or(center_target);
        let center_pose = if cfg!(test) || self.static_preview {
            center_target
        } else {
            advance_pose(current_center, center_target, dt)
        };
        self.center_pose = Some(center_pose);
        self.moving |= center_pose != center_target;
        self.back_poses.truncate(self.parents.len());
        for (index, parent) in self.parents.iter().enumerate() {
            let point = pos2(parent.x as f32, parent.y as f32);
            let zoom = self.pointer.map_or(1.0, |pointer| {
                let distance = point.distance(pos2(pointer.x as f32, pointer.y as f32));
                1.0 + 0.15 * (1.0 - distance / 64.0).clamp(0.0, 1.0)
            });
            let target = NodePose {
                center: point,
                radius: theme.item_radius * zoom,
            };
            if index >= self.back_poses.len() {
                self.back_poses.push(NodePose {
                    center: point,
                    radius: theme.center_radius,
                });
            }
            self.back_poses[index] = if cfg!(test) || self.static_preview {
                target
            } else {
                advance_pose(self.back_poses[index], target, dt)
            };
            self.moving |= self.back_poses[index] != target;
        }
        let label_time = (!(cfg!(test) || self.static_preview)).then_some(now);
        let mut labels_moving = false;
        let output = self.context.run(input, |context| {
            let painter = context.layer_painter(egui::LayerId::background());
            let progress = if cfg!(test) || self.static_preview {
                1.0
            } else {
                self.opened
                    .map_or(1.0, |time| (time.elapsed().as_secs_f32() / 0.15).min(1.0))
            };
            let mut painter = painter;
            painter.set_opacity(0.35 + progress * 0.65);
            let visual_scene = RadialScene {
                origin: Point::new(
                    f64::from(center_pose.center.x),
                    f64::from(center_pose.center.y),
                ),
                ..scene
            };
            labels_moving = appearance::Frame {
                scene: visual_scene,
                density: context.pixels_per_point(),
                theme,
                textures,
                pending_icons: &[],
                nodes: &self.poses,
                parents: &self.back_poses,
                angles: &angles,
                center_hovered: self.pointer.is_some_and(|p| {
                    (p.x - scene.origin.x).hypot(p.y - scene.origin.y)
                        < f64::from(theme.center_radius)
                }),
                center_radius: center_pose.radius,
            }
            .paint(&painter, label_time);
        });
        self.moving |= labels_moving || textures.text.borrow().pending();
        let primitives = self
            .context
            .tessellate(output.shapes, output.pixels_per_point);
        Frame {
            size: [width, height],
            viewport_origin,
            primitives,
            pixels_per_point: output.pixels_per_point,
            textures: output.textures_delta,
        }
    }

    #[cfg(windows)]
    pub(super) fn present(
        &mut self,
        window: &mut swirl_windows::window::Window,
        display: &swirl_windows::window::Display,
        scale: i32,
        scene: RadialScene,
        prepared: &PreparedMenuLabels,
        icons: &Arc<IconCatalog>,
    ) -> Result<(), String> {
        let size = [
            usize::try_from(display.width).map_err(|e| e.to_string())?,
            usize::try_from(display.height).map_err(|e| e.to_string())?,
        ];
        if scale < 1 || size.contains(&0) {
            return Err("Invalid screen extent".into());
        }
        let mut frame = self.frame(size, scale, scene, prepared, icons, Point::new(0., 0.));
        if window.present_gpu(
            display,
            frame.pixels_per_point,
            &mut frame.primitives,
            &frame.textures,
        ) {
            return self
                .painter
                .remember(&frame.textures)
                .map_err(|e| e.to_string());
        }
        window.paint(display, |pixels| {
            self.painter
                .paint(
                    pixels,
                    size,
                    frame.pixels_per_point,
                    &frame.primitives,
                    &frame.textures,
                )
                .map_err(|e| e.to_string())
        })
    }
}

pub(super) struct Frame {
    size: [usize; 2],
    viewport_origin: Point,
    primitives: Vec<egui::ClippedPrimitive>,
    pixels_per_point: f32,
    textures: egui::TexturesDelta,
}

impl Frame {
    fn full_damage(&self) -> DamageRect {
        DamageRect {
            x: 0,
            y: 0,
            width: i32::try_from(self.size[0]).expect("validated buffer width"),
            height: i32::try_from(self.size[1]).expect("validated buffer height"),
        }
    }

    fn damage(&self) -> DamageRect {
        let full = self.full_damage();
        if EguiRenderer::use_gpu() || self.viewport_origin != Point::new(0.0, 0.0) {
            return full;
        }
        // Use the final triangles, including text, antialiasing and every
        // moving ancestor. An estimated ring radius would miss dragged nodes.
        let mut bounds = Rect::NOTHING;
        for primitive in &self.primitives {
            let egui::epaint::Primitive::Mesh(mesh) = &primitive.primitive else {
                return full;
            };
            let visible = mesh.calc_bounds().intersect(primitive.clip_rect);
            if visible.is_positive() {
                bounds = bounds.union(visible);
            }
        }
        if !bounds.is_finite() || !bounds.is_positive() {
            return full;
        }
        let pixels = (bounds * self.pixels_per_point).expand(1.0);
        let x = (pixels.min.x.floor() as i32).clamp(0, full.width);
        let y = (pixels.min.y.floor() as i32).clamp(0, full.height);
        let right = (pixels.max.x.ceil() as i32).clamp(x, full.width);
        let bottom = (pixels.max.y.ceil() as i32).clamp(y, full.height);
        if right == x || bottom == y {
            return full;
        }
        DamageRect {
            x,
            y,
            width: right - x,
            height: bottom - y,
        }
    }
}

impl DamageRect {
    pub(super) fn clear(self, canvas: &mut [u8], stride: usize) {
        let start = self.x as usize * 4;
        let end = start + self.width as usize * 4;
        for row in canvas
            .chunks_exact_mut(stride)
            .skip(self.y as usize)
            .take(self.height as usize)
        {
            row[start..end].fill(0);
        }
    }
}

impl RingTextures {
    fn new(
        context: &Context,
        prepared: &PreparedMenuLabels,
        icons: &Arc<IconCatalog>,
        icon_scale: i32,
    ) -> Self {
        let mut text = resized_text::TextCache::default();
        let mut label_texture = |label: &PreparedLabel| {
            if label.mask().is_empty() {
                return None;
            }
            let pixels = label
                .mask()
                .iter()
                .map(|&alpha| Color32::from_rgba_premultiplied(alpha, alpha, alpha, alpha))
                .collect();
            let texture = context.load_texture(
                "label",
                ColorImage::new([label.width() as usize, label.height() as usize], pixels),
                TextureOptions::LINEAR,
            );
            text.register(&texture, label);
            Some(texture)
        };
        let ring = menu_ring(&prepared.menu, &prepared.path).expect("validated prepared path");
        let center = prepared.menu.menu.center_at(&prepared.path);
        let load_icon = |item: &swirl_core::menu::MenuItem| {
            icons.icon(item.id(), icon_scale).map(|icon| {
                let pixels = icon
                    .pixels_bgra()
                    .chunks_exact(4)
                    .map(|p| Color32::from_rgba_premultiplied(p[2], p[1], p[0], p[3]))
                    .collect();
                let tintable = icon
                    .pixels_bgra()
                    .chunks_exact(4)
                    .all(|p| p[0] == p[3] && p[1] == p[3] && p[2] == p[3]);
                let texture = context.load_texture(
                    "icon",
                    ColorImage::new([icon.width() as usize, icon.height() as usize], pixels),
                    TextureOptions::LINEAR,
                );
                IconTexture { texture, tintable }
            })
        };
        Self {
            brushes: gradient::Brushes::new(context, &prepared.menu.theme.gradients),
            menu: Arc::clone(&prepared.menu),
            icons: Arc::clone(icons),
            path: prepared.path.clone(),
            scale: prepared.scale,
            icon_scale,
            labels: (0..prepared.center_labels.len())
                .map(|i| prepared.center_labels.get(i).and_then(&mut label_texture))
                .collect(),
            file_labels: prepared.file_labels.clone(),
            item_labels: (0..prepared.item_labels.len())
                .map(|i| prepared.item_labels.get(i).and_then(&mut label_texture))
                .collect(),
            ring_label: prepared.ring_label.get(0).and_then(&mut label_texture),
            breadcrumb: (if center.is_some() {
                &prepared.breadcrumb_label
            } else {
                &prepared.ring_label
            })
            .get(0)
            .and_then(&mut label_texture),
            text: std::cell::RefCell::new(text),
            label_fades: std::cell::RefCell::default(),
            center_icon: center.and_then(load_icon),
            item_icons: ring.items.iter().map(load_icon).collect(),
        }
    }
}

fn icon_texture_scale(logical_size: f32, density: f32) -> i32 {
    let physical_size = logical_size.max(0.0) * density.max(0.0) * MAX_NODE_ZOOM;
    let scale = (physical_size / ICON_LOGICAL_SIZE_PX as f32).ceil() as i32;
    scale.clamp(MIN_ICON_SCALE, MAX_ICON_SCALE)
}

fn center(scene: RadialScene) -> Pos2 {
    pos2(scene.origin.x as f32, scene.origin.y as f32)
}

pub(super) fn sector_item_at(
    scene: RadialScene,
    theme: &Theme,
    angles: &[f64],
    point: Pos2,
) -> Option<usize> {
    node_targets(scene, angles, None, false, theme)
        .into_iter()
        .enumerate()
        .rev()
        .find(|(index, pose)| {
            let arc =
                appearance::item_arc(scene, theme, angles, *index, *pose, theme.center_radius);
            arc.contains(point)
        })
        .map(|(index, _)| index)
}

pub(super) fn content_centers(scene: RadialScene, theme: &Theme, angles: &[f64]) -> Vec<Pos2> {
    node_targets(scene, angles, None, false, theme)
        .into_iter()
        .enumerate()
        .map(|(index, pose)| {
            if matches!(
                theme.preset,
                crate::theme::Preset::Pie | crate::theme::Preset::Donut
            ) {
                appearance::item_arc(scene, theme, angles, index, pose, theme.center_radius)
                    .content_center()
            } else {
                pose.center
            }
        })
        .collect()
}
fn polar(origin: Pos2, angle: f32, radius: f32) -> Pos2 {
    origin + vec2(angle.cos(), angle.sin()) * radius
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct NodePose {
    center: Pos2,
    radius: f32,
}

fn advance_pose(current: NodePose, target: NodePose, dt: f32) -> NodePose {
    let alpha = 1.0 - (-dt / 0.045).exp();
    let mut next = NodePose {
        center: current.center.lerp(target.center, alpha),
        radius: current.radius + (target.radius - current.radius) * alpha,
    };
    if next.center.distance(target.center) < 0.1 {
        next.center = target.center;
    }
    if (next.radius - target.radius).abs() < 0.05 {
        next.radius = target.radius;
    }
    next
}

fn node_targets(
    scene: RadialScene,
    angles: &[f64],
    pointer: Option<Point>,
    dragging: bool,
    theme: &Theme,
) -> Vec<NodePose> {
    let origin = center(scene);
    (0..scene.item_count)
        .map(|index| {
            let nominal = node_center(scene, angles[index]);
            let radius = if matches!(
                theme.preset,
                crate::theme::Preset::Donut | crate::theme::Preset::Pie
            ) {
                theme.item_radius
            } else {
                let separation = angles
                    .iter()
                    .enumerate()
                    .filter(|(i, _)| *i != index)
                    .map(|(_, angle)| nominal.distance(node_center(scene, *angle)))
                    .fold(f32::INFINITY, f32::min);
                theme.item_radius.min((separation / 2.0 - 2.0).max(4.0))
            };
            let mut zoom = 1.0;
            if let Some(pointer) = pointer {
                let direction = pos2(pointer.x as f32, pointer.y as f32) - origin;
                if direction.length() > scene.dead_zone_px as f32 {
                    let alignment = direction
                        .normalized()
                        .dot((nominal - origin).normalized())
                        .max(0.0);
                    zoom += 0.1 * alignment.powi(4);
                }
            }
            if scene.selected == Some(index) {
                zoom = MAX_NODE_ZOOM;
            }
            let position = if dragging && scene.selected == Some(index) {
                pointer.map_or(nominal, |point| pos2(point.x as f32, point.y as f32))
            } else {
                origin + (nominal - origin) * zoom
            };
            NodePose {
                center: position,
                radius: radius * zoom,
            }
        })
        .collect()
}

fn node_center(scene: RadialScene, angle: f64) -> Pos2 {
    polar(
        center(scene),
        angle as f32,
        swirl_core::navigation::marking_ring_radius(scene.item_count, scene.parent.is_some())
            as f32,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repeated_parent_updates_keep_animation_progress() {
        let mut renderer = EguiRenderer::default();
        for path in [&[][..], &[Point::new(128., 240.)][..]] {
            renderer.set_parents(path);
            let pose = NodePose {
                center: pos2(75., 90.),
                radius: 32.,
            };
            let time = std::time::Instant::now();
            renderer.poses.push(pose);
            renderer.last_frame = Some(time);
            renderer.set_parents(path);
            assert_eq!(renderer.poses, [pose]);
            assert_eq!(renderer.last_frame, Some(time));
        }
        renderer.set_parents(&[]);
        assert!(renderer.poses.is_empty());
        assert!(renderer.last_frame.is_none());
    }

    #[test]
    fn icon_textures_cover_the_physical_draw_size() {
        assert_eq!(icon_texture_scale(13.0, 1.0), 1);
        assert_eq!(icon_texture_scale(28.0, 0.94), 2);
        assert_eq!(icon_texture_scale(28.0, 1.0), 2);
        assert_eq!(icon_texture_scale(28.0, 2.0), 4);
    }

    #[test]
    fn icon_texture_scale_stays_within_prepared_catalog_bounds() {
        assert_eq!(icon_texture_scale(0.0, 0.0), MIN_ICON_SCALE);
        assert_eq!(icon_texture_scale(64.0, 6.0), MAX_ICON_SCALE);
    }

    fn scene(count: usize) -> RadialScene {
        RadialScene {
            origin: Point::new(500.0, 500.0),
            item_count: count,
            dead_zone_px: 26.0,
            selected: None,
            branch_mask: 0,
            depth: 0,
            parent: None,
            rotation: 0.0,
        }
    }

    fn auto_angles(count: usize) -> Vec<f64> {
        (0..count)
            .map(|i| swirl_core::navigation::marking_angle(Point::new(0.0, 0.0), None, i, count))
            .collect()
    }

    #[test]
    fn fixed_positions_match_shared_hit_testing() {
        use swirl_core::menu::{Action, ItemAngle, MenuItem};
        let items: Vec<_> = [Some(270.0), None, Some(42.5), None]
            .into_iter()
            .map(|angle| {
                MenuItem::leaf("item", "Item", Action::exec(["true"]))
                    .with_angle(angle.and_then(ItemAngle::new))
            })
            .collect();
        let scene = scene(items.len());
        let angles = swirl_core::layout::item_angles(&items, scene.origin, None, 0.0);
        let nodes = node_targets(scene, &angles, None, false, &Theme::default());
        assert!((nodes[0].center.x - 500.0).abs() < 0.001);
        assert!((nodes[0].center.y - 368.0).abs() < 0.001);
        for (index, node) in nodes.iter().enumerate() {
            assert_eq!(
                swirl_core::layout::select_item(
                    &items,
                    scene.origin,
                    None,
                    Point::new(f64::from(node.center.x), f64::from(node.center.y)),
                    None,
                    swirl_core::geometry::GeometryConfig::default()
                )
                .unwrap(),
                Some(index)
            );
        }
    }

    #[test]
    fn enlarged_nodes_do_not_overlap_in_dense_rings() {
        for count in [4, 8, 12, 16, 32] {
            let nodes = node_targets(
                scene(count),
                &auto_angles(count),
                None,
                false,
                &Theme::default(),
            );
            for (i, a) in nodes.iter().enumerate() {
                for b in &nodes[i + 1..] {
                    assert!(a.radius >= 32.0 && a.center.distance(b.center) > a.radius + b.radius);
                }
            }
        }
    }

    #[test]
    fn dragged_item_follows_pointer_and_neighbors_expand() {
        let mut scene = scene(12);
        scene.selected = Some(0);
        let pointer = Point::new(680.0, 510.0);
        let nodes = node_targets(
            scene,
            &auto_angles(12),
            Some(pointer),
            true,
            &Theme::default(),
        );
        assert_eq!(nodes[0].center, pos2(680.0, 510.0));
        assert!(nodes[0].radius > 32.0 && nodes[1].radius > nodes[6].radius);
        let released = node_targets(scene, &auto_angles(12), None, false, &Theme::default());
        assert_ne!(released[0].center, nodes[0].center);
    }

    #[test]
    fn returning_parent_animation_starts_at_its_back_button() {
        let mut renderer = EguiRenderer::default();
        renderer.set_parents(&[Point::new(100.0, 100.0), Point::new(300.0, 100.0)]);
        let parent = NodePose {
            center: pos2(300.0, 100.0),
            radius: 32.0,
        };
        renderer.back_poses = vec![
            NodePose {
                center: pos2(100.0, 100.0),
                radius: 32.0,
            },
            parent,
        ];
        renderer.center_pose = Some(NodePose {
            center: pos2(500.0, 100.0),
            radius: 44.0,
        });
        renderer.set_parents(&[Point::new(500.0, 100.0)]);
        assert_eq!(renderer.center_pose, Some(parent));
        let target = NodePose {
            center: pos2(700.0, 100.0),
            radius: 44.0,
        };
        let first = advance_pose(renderer.center_pose.unwrap(), target, 1.0 / 60.0);
        assert!(first.center.x > parent.center.x && first.center.x < target.center.x);
    }

    #[test]
    fn animations_move_smoothly_then_stop_exactly_at_target() {
        let target = NodePose {
            center: pos2(200.0, 100.0),
            radius: 32.0,
        };
        let mut pose = NodePose {
            center: pos2(0.0, 0.0),
            radius: 44.0,
        };
        let first = advance_pose(pose, target, 1.0 / 60.0);
        assert!(
            first.center.x > 0.0 && first.center.x < target.center.x && first.radius < pose.radius
        );
        for _ in 0..120 {
            pose = advance_pose(pose, target, 1.0 / 120.0);
        }
        assert_eq!(pose, target);
        assert_eq!(advance_pose(pose, target, 1.0 / 60.0), target);
    }
}
