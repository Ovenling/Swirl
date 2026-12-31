//! The HWND still spans the monitor for input. Give DirectComposition only
//! the pixels touched by the wheel, its animated parents, labels and shadows.
use egui::{ClippedPrimitive, Rect, epaint::Primitive, vec2};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Viewport {
    pub offset: [u32; 2],
    pub size: [u32; 2],
}

impl Viewport {
    pub fn fit(screen: [u32; 2], scale: f32, jobs: &[ClippedPrimitive], old: Option<Self>) -> Self {
        let mut bounds = Rect::NOTHING;
        for job in jobs {
            let Primitive::Mesh(mesh) = &job.primitive else {
                return Self {
                    offset: [0, 0],
                    size: screen,
                };
            };
            let visible = mesh.calc_bounds().intersect(job.clip_rect);
            if visible.is_positive() {
                bounds = bounds.union(visible);
            }
        }
        if !bounds.is_positive() {
            return old.filter(|v| v.fits(screen)).unwrap_or(Self {
                offset: [0, 0],
                size: screen.map(|n| n.min(512)),
            });
        }
        let lo = (bounds.min * scale - vec2(2., 2.)).floor();
        let hi = (bounds.max * scale + vec2(2., 2.)).ceil();
        let mut next = Self {
            offset: [0; 2],
            size: [0; 2],
        };
        for axis in 0..2 {
            let n = screen[axis];
            let start = (lo[axis] as u32).min(n);
            let stop = (hi[axis] as u32).min(n);
            // Leave room around the opening pose and keep the swap chain
            // still while animating. Grow only when the artwork no longer fits.
            let desired = stop
                .saturating_sub(start)
                .saturating_add(128)
                .max((512. * scale) as u32)
                .next_multiple_of(128)
                .min(n);
            if let Some(previous) = old.filter(|v| v.fits(screen)) {
                let a = previous.offset[axis];
                let extent = previous.size[axis];
                if a <= start && stop <= a + extent && extent <= 2 * desired {
                    next.offset[axis] = a;
                    next.size[axis] = extent;
                    continue;
                }
            }
            next.size[axis] = desired;
            next.offset[axis] = start
                .midpoint(stop)
                .saturating_sub(desired / 2)
                .min(n - desired);
        }
        next
    }

    fn fits(self, screen: [u32; 2]) -> bool {
        (0..2).all(|i| self.offset[i] + self.size[i] <= screen[i])
    }

    pub fn translate(self, jobs: &mut [ClippedPrimitive], scale: f32, direction: f32) {
        let delta = vec2(self.offset[0] as f32, self.offset[1] as f32) * (direction / scale);
        for job in jobs {
            if let Primitive::Mesh(mesh) = &mut job.primitive {
                mesh.translate(delta);
                job.clip_rect = job.clip_rect.translate(delta);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{Color32, Mesh, pos2};

    fn wheel(x: f32, y: f32, r: f32) -> [ClippedPrimitive; 1] {
        let mut mesh = Mesh::default();
        mesh.add_colored_rect(
            Rect::from_center_size(pos2(x, y), vec2(2. * r, 2. * r)),
            Color32::WHITE,
        );
        [ClippedPrimitive {
            clip_rect: Rect::from_min_max(pos2(0., 0.), pos2(2560., 1440.)),
            primitive: Primitive::Mesh(mesh),
        }]
    }

    #[test]
    fn fractional_scale_keeps_corners_and_reuses_surface_during_open() {
        let screen = [3840, 2160];
        for (x, y) in [(0., 0.), (1600., 714.), (2560., 1440.)] {
            let vp = Viewport::fit(screen, 1.5, &wheel(x, y, 12.), None);
            assert_eq!(vp.size, [768, 768]);
            let mut open = wheel(x, y, 180.);
            assert_eq!(Viewport::fit(screen, 1.5, &open, Some(vp)), vp);
            let original = open[0].clip_rect;
            vp.translate(&mut open, 1.5, -1.);
            vp.translate(&mut open, 1.5, 1.);
            assert_eq!(original, open[0].clip_rect);
        }
    }

    #[test]
    fn drag_and_monitor_change_reposition_without_clipping() {
        let a = Viewport::fit([2560, 1440], 1., &wheel(1700., 1150., 110.), None);
        let b = Viewport::fit([2560, 1440], 1., &wheel(10., 5., 120.), Some(a));
        assert_eq!(a.size, b.size);
        assert_eq!(b.offset, [0, 0]);
        let c = Viewport::fit([800, 480], 1., &wheel(710., 200., 230.), Some(a));
        assert!(c.fits([800, 480]));
        assert!(c.offset[0] <= 480 && c.offset[0] + c.size[0] >= 800);
    }
}
