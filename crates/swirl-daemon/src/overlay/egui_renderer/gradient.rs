//! Small cached gradient textures, shared by native GPU and SHM painting.
#![allow(clippy::cast_precision_loss)]
use crate::theme::{Gradient, GradientSpace, Gradients};
use egui::{
    Color32, ColorImage, Context, Mesh, Painter, Rect, Shape, TextureHandle, TextureOptions, pos2,
    vec2,
};

pub(super) struct Brush {
    definition: Gradient,
    texture: TextureHandle,
}

/// A cached texture with per-item coordinates; moving items never rebuild it.
#[derive(Clone, Copy)]
pub(super) struct Fill<'a> {
    brush: &'a Brush,
    rotation: f32,
}

#[derive(Default)]
pub(super) struct Brushes {
    pub background: Option<Brush>,
    pub item: Option<Brush>,
    pub selected_item: Option<Brush>,
    pub center: Option<Brush>,
}
impl Brushes {
    pub fn new(ctx: &Context, gradients: &Gradients) -> Self {
        let mut brushes = Self::default();
        brushes.update(ctx, gradients);
        brushes
    }
    pub fn update(&mut self, ctx: &Context, gradients: &Gradients) {
        for (brush, definition) in [
            (&mut self.background, gradients.background),
            (&mut self.item, gradients.item),
            (&mut self.selected_item, gradients.selected_item),
            (&mut self.center, gradients.center),
        ] {
            match (brush.as_mut(), definition) {
                (Some(brush), Some(definition)) if brush.definition != definition => {
                    if brush.definition.from != definition.from
                        || brush.definition.to != definition.to
                        || brush.definition.angle.is_some() != definition.angle.is_some()
                    {
                        brush
                            .texture
                            .set(texture_image(definition), TextureOptions::LINEAR);
                    }
                    brush.definition = definition;
                }
                (None, Some(definition)) => {
                    *brush = Some(Brush {
                        definition,
                        texture: ctx.load_texture(
                            "theme-gradient",
                            texture_image(definition),
                            TextureOptions::LINEAR,
                        ),
                    });
                }
                (_, None) => *brush = None,
                _ => {}
            }
        }
    }
}

fn texture_image(gradient: Gradient) -> ColorImage {
    let (width, height) = if gradient.angle.is_some() {
        (256, 1)
    } else {
        (128, 128)
    };
    let mut pixels = Vec::with_capacity(width * height);
    let from = egui::Rgba::from(gradient.from);
    let to = egui::Rgba::from(gradient.to);
    for y in 0..height {
        for x in 0..width {
            let t = if height == 1 {
                x as f32 / (width - 1) as f32
            } else {
                (vec2(
                    x as f32 / (width - 1) as f32,
                    y as f32 / (height - 1) as f32,
                ) - vec2(0.5, 0.5))
                .length()
                    * 2.0
            };
            pixels.push(Color32::from(egui::lerp(from..=to, t.clamp(0.0, 1.0))));
        }
    }
    ColorImage::new([width, height], pixels)
}

impl Brush {
    pub fn at_rotation(&self, rotation: f32) -> Fill<'_> {
        Fill {
            brush: self,
            rotation,
        }
    }
}

impl Fill<'_> {
    /// Donut slices use their actual bounds measured along the rotating axes.
    pub fn apply_to_slice(&self, mesh: &mut Mesh) {
        let rotation =
            egui::emath::Rot2::from_angle(if self.brush.definition.space == GradientSpace::Item {
                self.rotation
            } else {
                0.0
            });
        let local: Vec<_> = mesh
            .vertices
            .iter()
            .map(|vertex| (rotation.inverse() * vertex.pos.to_vec2()).to_pos2())
            .collect();
        let bounds = Rect::from_points(&local);
        self.apply(
            mesh,
            Rect::from_center_size(
                (rotation * bounds.center().to_vec2()).to_pos2(),
                bounds.size(),
            ),
        );
    }

    pub fn apply(&self, mesh: &mut Mesh, bounds: Rect) {
        let definition = self.brush.definition;
        let rotation = egui::emath::Rot2::from_angle(if definition.space == GradientSpace::Item {
            -self.rotation
        } else {
            0.0
        });
        let size = bounds.size().max(vec2(1.0, 1.0));
        let origin = definition
            .origin
            .map(|p| (vec2(p.inline, p.block) - vec2(0.5, 0.5)) * size);
        mesh.texture_id = self.brush.texture.id();
        for vertex in &mut mesh.vertices {
            let p = rotation * (vertex.pos - bounds.center());
            vertex.uv = definition.angle.map_or_else(
                || (vec2(0.5, 0.5) + (p - origin.unwrap_or_default()) / size).to_pos2(),
                |angle| {
                    let radians = angle.to_radians();
                    let direction = vec2(radians.cos(), radians.sin());
                    let end = 0.5 * size.dot(direction.abs());
                    let start = origin.map_or(-end, |origin| origin.dot(direction));
                    // An origin on the ending edge gives a zero-length transition.
                    let t = (p.dot(direction) - start) / (end - start).max(1e-6);
                    pos2(t, 0.5)
                },
            );
        }
    }
    /// Tessellation supplies the same antialiasing fringe as solid shapes.
    pub fn paint(&self, painter: &Painter, shape: Shape, bounds: Rect) {
        let shapes = vec![egui::epaint::ClippedShape {
            clip_rect: painter.clip_rect(),
            shape,
        }];
        for primitive in painter
            .ctx()
            .tessellate(shapes, painter.ctx().pixels_per_point())
        {
            if let egui::epaint::Primitive::Mesh(mut mesh) = primitive.primitive {
                self.apply(&mut mesh, bounds);
                painter.add(Shape::mesh(mesh));
            }
        }
    }
}

pub(super) fn rectangle(
    painter: &Painter,
    rect: Rect,
    rounding: f32,
    color: Color32,
    brush: Option<&Brush>,
) {
    if let Some(brush) = brush {
        brush.at_rotation(0.0).paint(
            painter,
            Shape::rect_filled(rect, rounding, Color32::WHITE),
            rect,
        );
    } else {
        painter.rect_filled(rect, rounding, color);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::GradientOrigin;

    #[test]
    fn item_coordinates_rotate_origins_and_directions_without_reuploading_artwork() {
        let ctx = Context::default();
        let mut brushes = Brushes::default();
        let mut definition = Gradient {
            from: Color32::RED,
            to: Color32::BLUE,
            angle: Some(0.0),
            space: GradientSpace::Item,
            origin: Some(GradientOrigin {
                inline: 0.25,
                block: 0.75,
            }),
        };
        let bounds = Rect::from_center_size(pos2(200.0, 200.0), vec2(100.0, 100.0));
        for (step, angle) in [Some(0.0), Some(90.0), Some(37.0), None]
            .into_iter()
            .enumerate()
        {
            definition.angle = angle;
            let frame = ctx.run(egui::RawInput::default(), |ctx| {
                brushes.update(
                    ctx,
                    &Gradients {
                        item: Some(definition),
                        ..Default::default()
                    },
                );
                let brush = brushes.item.as_ref().unwrap();
                for degrees in [0.0_f32, 90.0, 180.0, 270.0, 45.0] {
                    let rotation = egui::emath::Rot2::from_angle(degrees.to_radians());
                    let point = definition.origin.unwrap();
                    let origin = (vec2(point.inline, point.block) - vec2(0.5, 0.5)) * bounds.size();
                    let delta = angle.map_or(vec2(0.0, 0.0), |angle| {
                        let direction = vec2(angle.to_radians().cos(), angle.to_radians().sin());
                        direction
                            * (50.0 * (direction.x.abs() + direction.y.abs())
                                - origin.dot(direction))
                    });
                    let mut mesh = Mesh::default();
                    mesh.colored_vertex(bounds.center() + rotation * origin, Color32::WHITE);
                    mesh.colored_vertex(
                        bounds.center() + rotation * (origin + delta),
                        Color32::WHITE,
                    );
                    brush
                        .at_rotation(degrees.to_radians())
                        .apply(&mut mesh, bounds);
                    if angle.is_some() {
                        assert!(mesh.vertices[0].uv.x.abs() < 0.0001);
                        assert!((mesh.vertices[1].uv.x - 1.0).abs() < 0.0001);
                    } else {
                        assert!(mesh.vertices[0].uv.distance(pos2(0.5, 0.5)) < 0.0001);
                    }
                }
            });
            if step == 1 || step == 2 {
                let texture = brushes.item.as_ref().unwrap().texture.id();
                assert!(
                    !frame
                        .textures_delta
                        .set
                        .iter()
                        .any(|(id, _)| *id == texture)
                );
            }
            // The next frame moves the origin too, without changing its colors.
            definition.origin = Some(GradientOrigin {
                inline: 0.35 + step as f32 * 0.1,
                block: 0.75,
            });
        }
    }

    #[test]
    fn origins_on_edges_are_finite_and_screen_space_does_not_rotate() {
        let ctx = Context::default();
        let rect = Rect::from_min_size(pos2(0.0, 0.0), vec2(200.0, 80.0));
        for angle in [0.0_f32, 90.0, 180.0, 270.0, 360.0] {
            let definition = Gradient {
                from: Color32::RED,
                to: Color32::BLUE,
                angle: Some(angle),
                space: GradientSpace::Screen,
                origin: Some(GradientOrigin {
                    inline: 1.0,
                    block: 1.0,
                }),
            };
            let brushes = Brushes::new(
                &ctx,
                &Gradients {
                    item: Some(definition),
                    ..Default::default()
                },
            );
            let mut mesh = Mesh::default();
            for point in [rect.min, rect.center(), rect.max] {
                mesh.colored_vertex(point, Color32::WHITE);
            }
            let mut rotated = mesh.clone();
            let brush = brushes.item.as_ref().unwrap();
            brush.at_rotation(0.0).apply(&mut mesh, rect);
            brush.at_rotation(1.2).apply(&mut rotated, rect);
            assert_eq!(mesh.vertices, rotated.vertices);
            assert!(mesh.vertices.iter().all(|vertex| vertex.uv.is_finite()));
        }
    }

    #[test]
    fn rendered_gradients_change_direction_and_opacity_without_stale_textures() {
        let ctx = Context::default();
        let rect = Rect::from_min_size(pos2(0.0, 0.0), vec2(64.0, 64.0));
        let mut brushes = Brushes::default();
        let mut software = crate::egui_shm::SoftwarePainter::default();
        let mut draw = |angle| {
            let definition = Gradient {
                from: Color32::from_rgba_unmultiplied(255, 0, 0, 128),
                to: Color32::from_rgba_unmultiplied(0, 0, 255, 32),
                angle,
                space: GradientSpace::Screen,
                origin: None,
            };
            let frame = ctx.run(
                egui::RawInput {
                    screen_rect: Some(rect),
                    ..Default::default()
                },
                |ctx| {
                    brushes.update(
                        ctx,
                        &Gradients {
                            background: Some(definition),
                            ..Default::default()
                        },
                    );
                    let painter = ctx.layer_painter(egui::LayerId::background());
                    rectangle(
                        &painter,
                        rect,
                        0.0,
                        Color32::TRANSPARENT,
                        brushes.background.as_ref(),
                    );
                },
            );
            let mut bytes = vec![0; 64 * 64 * 4];
            software
                .paint(
                    &mut bytes,
                    [64, 64],
                    1.0,
                    &ctx.tessellate(frame.shapes, 1.0),
                    &frame.textures_delta,
                )
                .unwrap();
            bytes
        };
        let horizontal = draw(Some(0.0));
        let vertical = draw(Some(90.0));
        let radial = draw(None);
        let pixel = |bytes: &[u8], x: usize, y: usize| -> [u8; 4] {
            bytes[(y * 64 + x) * 4..(y * 64 + x + 1) * 4]
                .try_into()
                .unwrap()
        };
        for (from, to) in [
            (pixel(&horizontal, 1, 32), pixel(&horizontal, 62, 32)),
            (pixel(&vertical, 32, 1), pixel(&vertical, 32, 62)),
            (pixel(&radial, 32, 32), pixel(&radial, 0, 0)),
        ] {
            assert!(
                from[2] > from[0] && to[0] > to[2],
                "red to blue: {from:?}, {to:?}"
            );
            assert!(
                (120..=128).contains(&from[3]) && (32..=40).contains(&to[3]),
                "stop opacity: {from:?}, {to:?}"
            );
        }
        assert_eq!(horizontal, draw(Some(0.0)));
    }

    #[test]
    fn gradient_stops_preserve_alpha_and_linear_endpoints() {
        let definition = Gradient {
            from: Color32::from_rgba_unmultiplied(255, 0, 0, 128),
            to: Color32::TRANSPARENT,
            angle: Some(90.0),
            space: GradientSpace::Screen,
            origin: None,
        };
        let image = texture_image(definition);
        assert_eq!(image.pixels[0], definition.from);
        assert_eq!(image.pixels[255], definition.to);
        assert!((60..=68).contains(&image.pixels[128].a()));
        let image = texture_image(Gradient {
            angle: None,
            ..definition
        });
        assert_eq!(image.pixels[0].a(), 0);
        assert!((125..=128).contains(&image.pixels[64 * 128 + 64].a()));
    }
}
