//! Experimental hardware renderer with synchronous BGRA readback for `wl_shm`.

use crate::egui_shm::PaintError;
use egui::epaint::{ClippedPrimitive, Primitive, textures::TexturesDelta};
use std::{borrow::Cow, sync::mpsc, time::Duration};

pub(crate) struct GpuPainter {
    device: wgpu::Device,
    queue: wgpu::Queue,
    renderer: egui_wgpu::Renderer,
    target: Option<Target>,
}

struct Target {
    size: [u32; 2],
    texture: wgpu::Texture,
    readback: wgpu::Buffer,
    padded_row_bytes: u32,
}

struct UnmapOnDrop<'a>(&'a wgpu::Buffer);

impl Drop for UnmapOnDrop<'_> {
    fn drop(&mut self) {
        self.0.unmap();
    }
}

impl GpuPainter {
    pub(crate) fn new() -> Result<Self, PaintError> {
        let instance = wgpu::Instance::new(&wgpu::InstanceDescriptor {
            backends: wgpu::Backends::VULKAN,
            ..Default::default()
        });
        let adapter = futures_lite::future::block_on(instance.request_adapter(
            &wgpu::RequestAdapterOptions {
                power_preference: wgpu::PowerPreference::HighPerformance,
                force_fallback_adapter: false,
                compatible_surface: None,
            },
        ))
        .map_err(|error| PaintError::Gpu(error.to_string()))?;
        let info = adapter.get_info();
        if !matches!(
            info.device_type,
            wgpu::DeviceType::DiscreteGpu | wgpu::DeviceType::IntegratedGpu
        ) {
            return Err(PaintError::Gpu(format!(
                "hardware GPU required; found {info:?}"
            )));
        }
        let (device, queue) =
            futures_lite::future::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
                label: Some("Swirl experimental GPU"),
                ..Default::default()
            }))
            .map_err(|error| PaintError::Gpu(error.to_string()))?;
        let renderer = egui_wgpu::Renderer::new(
            &device,
            wgpu::TextureFormat::Bgra8Unorm,
            egui_wgpu::RendererOptions::PREDICTABLE,
        );
        eprintln!(
            "event=experimental_gpu adapter={:?} backend={:?} device_type={:?}",
            info.name, info.backend, info.device_type
        );
        Ok(Self {
            device,
            queue,
            renderer,
            target: None,
        })
    }

    /// Wait for rendering and readback before the caller attaches its SHM buffer.
    /// This deliberately includes the transfer cost in opening latency.
    #[allow(clippy::too_many_lines)]
    pub(crate) fn paint_viewport(
        &mut self,
        canvas: &mut [u8],
        size: [usize; 2],
        pixels_per_point: f32,
        primitives: &[ClippedPrimitive],
        delta: &TexturesDelta,
        origin: egui::Vec2,
    ) -> Result<(), PaintError> {
        let result = self.paint_inner(canvas, size, pixels_per_point, primitives, delta, origin);
        for id in &delta.free {
            self.renderer.free_texture(id);
        }
        result
    }

    #[allow(clippy::too_many_lines)]
    fn paint_inner(
        &mut self,
        canvas: &mut [u8],
        size: [usize; 2],
        pixels_per_point: f32,
        primitives: &[ClippedPrimitive],
        delta: &TexturesDelta,
        origin: egui::Vec2,
    ) -> Result<(), PaintError> {
        if size.contains(&0)
            || size[0].checked_mul(size[1]).and_then(|n| n.checked_mul(4)) != Some(canvas.len())
            || !pixels_per_point.is_finite()
            || pixels_per_point <= 0.0
            || !origin.is_finite()
        {
            return Err(PaintError::InvalidCanvas);
        }
        let size = [
            u32::try_from(size[0]).map_err(|_| PaintError::InvalidCanvas)?,
            u32::try_from(size[1]).map_err(|_| PaintError::InvalidCanvas)?,
        ];
        if size
            .iter()
            .any(|n| *n > self.device.limits().max_texture_dimension_2d)
        {
            return Err(PaintError::InvalidCanvas);
        }
        if primitives
            .iter()
            .any(|job| !matches!(&job.primitive, Primitive::Mesh(mesh) if mesh.is_valid()))
        {
            return Err(PaintError::UnsupportedPrimitive);
        }
        // egui-wgpu expects viewport-local logical positions. Preserve infinite clip endpoints.
        let jobs = if origin == egui::Vec2::ZERO {
            Cow::Borrowed(primitives)
        } else {
            let mut jobs = primitives.to_vec();
            for job in &mut jobs {
                job.clip_rect = egui::Rect::from_min_max(
                    job.clip_rect.min - origin,
                    job.clip_rect.max - origin,
                );
                if let Primitive::Mesh(mesh) = &mut job.primitive {
                    for vertex in &mut mesh.vertices {
                        vertex.pos -= origin;
                    }
                }
            }
            Cow::Owned(jobs)
        };
        for (id, update) in &delta.set {
            self.renderer
                .update_texture(&self.device, &self.queue, *id, update);
        }
        if self
            .target
            .as_ref()
            .is_none_or(|target| target.size != size)
        {
            let padded_row_bytes = (size[0] * 4).div_ceil(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT)
                * wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
            let texture = self.device.create_texture(&wgpu::TextureDescriptor {
                label: Some("Swirl BGRA target"),
                size: wgpu::Extent3d {
                    width: size[0],
                    height: size[1],
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Bgra8Unorm,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
                view_formats: &[],
            });
            let readback = self.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("Swirl BGRA readback"),
                size: u64::from(padded_row_bytes) * u64::from(size[1]),
                usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
                mapped_at_creation: false,
            });
            self.target = Some(Target {
                size,
                texture,
                readback,
                padded_row_bytes,
            });
        }
        let target = self.target.as_ref().expect("allocated GPU target");
        let screen = egui_wgpu::ScreenDescriptor {
            size_in_pixels: size,
            pixels_per_point,
        };
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("Swirl opening frame"),
            });
        let commands =
            self.renderer
                .update_buffers(&self.device, &self.queue, &mut encoder, &jobs, &screen);
        let view = target
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());
        {
            let mut pass = encoder
                .begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("Swirl menu"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: &view,
                        depth_slice: None,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                            store: wgpu::StoreOp::Store,
                        },
                    })],
                    depth_stencil_attachment: None,
                    timestamp_writes: None,
                    occlusion_query_set: None,
                })
                .forget_lifetime();
            self.renderer.render(&mut pass, &jobs, &screen);
        }
        encoder.copy_texture_to_buffer(
            target.texture.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &target.readback,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(target.padded_row_bytes),
                    rows_per_image: Some(size[1]),
                },
            },
            wgpu::Extent3d {
                width: size[0],
                height: size[1],
                depth_or_array_layers: 1,
            },
        );
        let submission = self
            .queue
            .submit(commands.into_iter().chain([encoder.finish()]));
        let (sender, receiver) = mpsc::channel();
        let slice = target.readback.slice(..);
        // Cancel a pending map even when polling or receiving fails. Mapped views
        // below are dropped before this guard resets the buffer for the next frame.
        let _unmap = UnmapOnDrop(&target.readback);
        slice.map_async(wgpu::MapMode::Read, move |result| {
            let _ = sender.send(result);
        });
        self.device
            .poll(wgpu::PollType::Wait {
                submission_index: Some(submission),
                timeout: Some(Duration::from_secs(5)),
            })
            .map_err(|error| PaintError::Gpu(error.to_string()))?;
        receiver
            .recv_timeout(Duration::from_secs(5))
            .map_err(|error| PaintError::Gpu(error.to_string()))?
            .map_err(|error| PaintError::Gpu(error.to_string()))?;
        {
            let mapped = slice.get_mapped_range();
            let row_bytes = size[0] as usize * 4;
            for (source, destination) in mapped
                .chunks_exact(target.padded_row_bytes as usize)
                .zip(canvas.chunks_exact_mut(row_bytes))
            {
                destination.copy_from_slice(&source[..row_bytes]);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::egui_shm::SoftwarePainter;
    use egui::epaint::{ClippedPrimitive, ImageDelta, Mesh, Primitive, textures::TexturesDelta};
    use egui::{Color32, ColorImage, Rect, TextureId, TextureOptions, pos2, vec2};

    #[test]
    #[ignore = "requires a hardware Vulkan adapter; run explicitly for the GPU experiment"]
    fn readback_cleanup_cancels_pending_map_and_allows_remapping() {
        let gpu = GpuPainter::new().unwrap();
        let buffer = gpu.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("readback cleanup test"),
            size: 256,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let (sender, receiver) = mpsc::channel();
        let failing_readback = || {
            let _unmap = UnmapOnDrop(&buffer);
            buffer
                .slice(..)
                .map_async(wgpu::MapMode::Read, move |result| {
                    sender.send(result).unwrap();
                });
            Err::<(), _>(PaintError::Gpu("readback aborted before polling".into()))
        };
        assert!(failing_readback().is_err());
        gpu.device
            .poll(wgpu::PollType::wait_indefinitely())
            .unwrap();
        assert!(
            receiver.recv().unwrap().is_err(),
            "aborted readback must cancel its map request"
        );
        let (sender, receiver) = mpsc::channel();
        buffer
            .slice(..)
            .map_async(wgpu::MapMode::Read, move |result| {
                sender.send(result).unwrap();
            });
        gpu.device
            .poll(wgpu::PollType::wait_indefinitely())
            .unwrap();
        receiver.recv().unwrap().unwrap();
        buffer.unmap();
    }

    #[test]
    #[ignore = "requires a hardware Vulkan adapter; run explicitly for the GPU experiment"]
    fn gpu_matches_cpu_alpha_texture_updates_translation_and_row_padding() {
        let mut gpu = GpuPainter::new().expect("hardware renderer");
        let mut cpu = SoftwarePainter::default();
        let id = TextureId::Managed(42);
        let mut mesh = Mesh::with_texture(id);
        mesh.add_rect_with_uv(
            Rect::from_min_max(pos2(11.0, 21.0), pos2(18.0, 28.0)),
            Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)),
            Color32::from_rgba_unmultiplied(80, 160, 240, 128),
        );
        let jobs = [ClippedPrimitive {
            clip_rect: Rect::EVERYTHING,
            primitive: Primitive::Mesh(mesh),
        }];
        for (step, size) in [[19, 11], [23, 13]].into_iter().enumerate() {
            let delta = TexturesDelta {
                set: vec![(
                    id,
                    if step == 0 {
                        ImageDelta::full(
                            ColorImage::filled([2, 2], Color32::WHITE),
                            TextureOptions::NEAREST,
                        )
                    } else {
                        ImageDelta::partial(
                            [0, 0],
                            ColorImage::filled([2, 2], Color32::GRAY),
                            TextureOptions::NEAREST,
                        )
                    },
                )],
                free: if step == 1 { vec![id] } else { vec![] },
            };
            let mut expected = vec![0; size[0] * size[1] * 4];
            let mut actual = vec![0; expected.len()];
            cpu.paint_viewport(&mut expected, size, 1.0, &jobs, &delta, vec2(10.0, 20.0))
                .unwrap();
            gpu.paint_viewport(&mut actual, size, 1.0, &jobs, &delta, vec2(10.0, 20.0))
                .unwrap();
            assert!(expected.iter().any(|byte| *byte != 0));
            let max_difference = actual
                .iter()
                .zip(&expected)
                .map(|(a, b)| a.abs_diff(*b))
                .max()
                .unwrap();
            assert!(
                max_difference <= 1,
                "BGRA mismatch: max difference {max_difference}"
            );
            assert_eq!(
                &actual[..4],
                &[0, 0, 0, 0],
                "background must stay transparent"
            );
        }
    }

    #[test]
    #[ignore = "requires a hardware Vulkan adapter; run explicitly for the GPU experiment"]
    #[allow(clippy::cast_precision_loss, clippy::too_many_lines)]
    fn twenty_item_menu_preserves_gpu_geometry_icons_labels_and_transparency() {
        use crate::{
            config::ValidatedConfig, icon_catalog::IconCatalog, overlay::preview::PreviewRenderer,
        };
        use std::{fmt::Write as _, sync::Arc};
        let mut gpu = GpuPainter::new().unwrap();
        for preset in ["round", "pie"] {
            let mut source = format!(
                "schemaVersion = 1\ndefaultMenu = \"main\"\n[theme]\npreset = \"{preset}\"\n[[menus]]\nid = \"main\"\nlabel = \"Twenty items\"\n"
            );
            for index in 0..20 {
                writeln!(source, "[[menus.items]]\nid = \"item-{index}\"\nlabel = \"Item {index}\"\nicon = \"lucide:rocket\"\n[menus.items.action]\ntype = \"exec\"\nargv = [\"true\"]").unwrap();
            }
            let config = ValidatedConfig::parse(&source).unwrap();
            let menu = config.default_menu();
            assert_eq!(menu.menu.items.len(), 20);
            let icons = Arc::new(IconCatalog::prepare(&config));
            let mut preview = PreviewRenderer::new().unwrap();
            let ctx = egui::Context::default();
            let mut cpu = SoftwarePainter::default();
            for (step, scale) in [1, 2, 1].into_iter().enumerate() {
                let logical_extent = PreviewRenderer::geometry(&menu, &[], None)
                    .unwrap()
                    .logical_size;
                let size = [usize::from(logical_extent) * scale; 2];
                let mut input = egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(
                        pos2(0.0, 0.0),
                        vec2(f32::from(logical_extent), f32::from(logical_extent)),
                    )),
                    ..Default::default()
                };
                input
                    .viewports
                    .entry(egui::ViewportId::ROOT)
                    .or_default()
                    .native_pixels_per_point = Some(scale as f32);
                let output = ctx.run(input, |ctx| {
                    preview
                        .paint(
                            &ctx.layer_painter(egui::LayerId::background()),
                            &menu,
                            &icons,
                            &[],
                            (step == 1).then_some(7),
                            scale as f32,
                        )
                        .unwrap();
                });
                let primitives = ctx.tessellate(output.shapes, output.pixels_per_point);
                let mut expected = vec![0; size[0] * size[1] * 4];
                let mut actual = vec![0; expected.len()];
                cpu.paint(
                    &mut expected,
                    size,
                    output.pixels_per_point,
                    &primitives,
                    &output.textures_delta,
                )
                .unwrap();
                gpu.paint_viewport(
                    &mut actual,
                    size,
                    output.pixels_per_point,
                    &primitives,
                    &output.textures_delta,
                    egui::Vec2::ZERO,
                )
                .unwrap();
                let visible = expected.chunks_exact(4).filter(|p| p[3] > 0).count();
                let significant = actual
                    .chunks_exact(4)
                    .zip(expected.chunks_exact(4))
                    .filter(|(a, b)| a.iter().zip(*b).any(|(x, y)| x.abs_diff(*y) > 4))
                    .count();
                println!(
                    "preset={preset} scale={scale} visible_pixels={visible} significant_difference_pixels={significant}"
                );
                assert!(visible > 1000, "menu content missing");
                assert!(
                    significant < visible / 50,
                    "menu geometry/alpha differs for {preset} scale {scale}"
                );
                assert_eq!(&actual[..4], &[0, 0, 0, 0]);
                if let Ok(directory) = std::env::var("SWIRL_GPU_FIXTURES") {
                    for (backend, pixels) in [("cpu", &expected), ("gpu", &actual)] {
                        let path = std::path::Path::new(&directory)
                            .join(format!("{preset}-{scale}-{step}-{backend}.png"));
                        save_png(&path, pixels, size);
                    }
                }
            }
        }
    }

    fn save_png(path: &std::path::Path, pixels: &[u8], size: [usize; 2]) {
        let rgba: Vec<_> = pixels
            .chunks_exact(4)
            .flat_map(|p| [p[2], p[1], p[0], p[3]])
            .collect();
        let mut encoder = png::Encoder::new(
            std::fs::File::create(path).unwrap(),
            u32::try_from(size[0]).unwrap(),
            u32::try_from(size[1]).unwrap(),
        );
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        encoder
            .write_header()
            .unwrap()
            .write_image_data(&rgba)
            .unwrap();
    }
}
