//! Direct3D 12 presentation for the editor and transparent radial menu.
//! Each GUI process owns its device and never reads a rendered frame back.
mod viewport;
use egui::{ClippedPrimitive, TexturesDelta};
use ovenling_windows::{
    composition::Composition,
    dx12_27::{self, Presenter, ScreenDescriptor, Target},
};
use std::{
    panic::{AssertUnwindSafe, catch_unwind},
    sync::atomic::Ordering,
};
use viewport::Viewport;

struct Overlay {
    visual: Composition,
    viewport: Option<Viewport>,
}

pub struct Gpu {
    // The swap chain is released before its composition target.
    presenter: Presenter,
    composition: Option<Overlay>,
}

impl Gpu {
    pub fn editor(window: impl Into<wgpu::SurfaceTarget<'static>>) -> Option<Self> {
        Self::open(|instance| Some((instance.create_surface(window).ok()?, None)))
    }

    pub(crate) fn overlay(handle: windows_sys::Win32::Foundation::HWND) -> Option<Self> {
        Self::open(|instance| {
            // SAFETY: the overlay owns a live HWND on this thread. The target
            // and wgpu each retain the visual, and drop before DestroyWindow.
            let visual = unsafe { Composition::new(handle) }.ok()?;
            let surface = visual.surface_27(instance).ok()?;
            Some((
                surface,
                Some(Overlay {
                    visual,
                    viewport: None,
                }),
            ))
        })
    }

    fn open(
        create: impl FnOnce(&wgpu::Instance) -> Option<(wgpu::Surface<'static>, Option<Overlay>)>,
    ) -> Option<Self> {
        let mode = std::env::var("SWIRL_RENDERER").unwrap_or_default();
        let result = catch_unwind(AssertUnwindSafe(|| {
            if mode == "cpu" {
                return None;
            }
            let instance = dx12_27::instance();
            let (surface, composition) = create(&instance)?;
            let target = if composition.is_some() {
                Target::Overlay
            } else {
                Target::Window
            };
            let presenter = futures_lite::future::block_on(Presenter::open(
                &instance,
                surface,
                target,
                mode == "dx12",
                |error| {
                    if let Some(err) = error {
                        eprintln!("Swirl D3D12 error: {err}");
                    }
                },
            ))?;
            if !mode.is_empty() {
                eprintln!("Swirl renderer: D3D12 ({})", presenter.adapter_name);
            }
            Some(Self {
                presenter,
                composition,
            })
        }))
        .ok()
        .flatten();
        if result.is_none() && !mode.is_empty() {
            eprintln!("Swirl renderer: CPU");
        }
        result
    }

    pub(crate) fn paint_overlay(
        &mut self,
        screen: [u32; 2],
        scale: f32,
        jobs: &mut [ClippedPrimitive],
        delta: &TexturesDelta,
    ) -> bool {
        let Some(c) = self.composition.as_mut() else {
            return false;
        };
        let next = Viewport::fit(screen, scale, jobs, c.viewport);
        let moved = c.viewport != Some(next);
        // configure() already commits the visual when allocating a swap chain.
        let offset_only =
            moved && self.presenter.configured && c.viewport.is_some_and(|v| v.size == next.size);
        if moved {
            if c.visual
                .offset(next.offset[0] as f32, next.offset[1] as f32)
                .is_err()
            {
                return false;
            }
            c.viewport = Some(next);
            if std::env::var_os("SWIRL_FRAME_PROFILE").is_some() {
                eprintln!("Swirl viewport {next:?} on {screen:?}");
            }
        }
        next.translate(jobs, scale, -1.);
        if self.paint(next.size, scale, jobs, delta) && (!offset_only || self.commit_offset()) {
            return true;
        }
        // The retained CPU painter consumes desktop-relative vertices.
        next.translate(jobs, scale, 1.);
        false
    }

    fn commit_offset(&self) -> bool {
        self.composition
            .as_ref()
            .is_some_and(|c| c.visual.commit().is_ok())
    }

    /// On failure the caller discards this renderer and repaints the same
    /// primitives with the retained CPU textures.
    pub fn paint(
        &mut self,
        size: [u32; 2],
        scale: f32,
        jobs: &[ClippedPrimitive],
        delta: &TexturesDelta,
    ) -> bool {
        let ok = catch_unwind(AssertUnwindSafe(|| self.draw(size, scale, jobs, delta)))
            .ok()
            .flatten()
            .is_some()
            && !self.presenter.failed.load(Ordering::Acquire);
        if !ok {
            eprintln!("Swirl renderer: CPU (D3D12 presentation unavailable)");
        }
        ok
    }

    fn configure(&mut self, size: [u32; 2]) -> Option<()> {
        self.presenter.configure(size);
        if let Some(c) = &self.composition {
            c.visual.commit().ok()?;
        }
        Some(())
    }

    fn draw(
        &mut self,
        size: [u32; 2],
        scale: f32,
        jobs: &[ClippedPrimitive],
        delta: &TexturesDelta,
    ) -> Option<()> {
        if !self.presenter.supports(size) {
            return None;
        }
        if self.presenter.needs_configure(size) {
            self.configure(size)?;
        }
        let frame = match self.presenter.surface.get_current_texture() {
            Ok(f) => f,
            Err(wgpu::SurfaceError::Outdated | wgpu::SurfaceError::Timeout) => {
                self.configure(size)?;
                self.presenter.surface.get_current_texture().ok()?
            }
            Err(_) => return None,
        };
        let screen = ScreenDescriptor {
            size_in_pixels: size,
            pixels_per_point: scale,
        };
        self.presenter.upload(delta);
        let encoder = self
            .presenter
            .device
            .create_command_encoder(&Default::default());
        self.presenter.present(
            frame,
            encoder,
            screen,
            jobs,
            wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
        );
        self.presenter.free(delta);
        Some(())
    }
}
