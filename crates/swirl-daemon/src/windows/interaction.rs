//! One live invocation. Pointer and keyboard paths share Swirl's navigation model.
use super::{Active, Arc, FileWheel, Input, MenuItem, Navigation, Point, route};
use std::time::Duration;
use swirl_core::{
    menu::ItemShortcut,
    navigation::{NavigationTransition, marking_ring_radius},
};
use swirl_windows::drop_target::Event;

#[derive(Clone, Copy)]
pub(super) enum Decision {
    Continue,
    Cancel,
    Choose,
    Center,
}

impl Active {
    fn local(&self, x: i32, y: i32) -> Point {
        Point::new(
            f64::from(x) / self.display.scale,
            f64::from(y) / self.display.scale,
        )
    }

    fn radius(&self) -> f64 {
        marking_ring_radius(
            self.nav
                .current_ring(&self.menu.menu)
                .map_or(0, <[MenuItem]>::len),
            !self.nav.path().is_empty(),
        )
    }

    fn changed(&mut self) {
        self.generation += 1;
        self.dirty = true;
        self.pointer = None;
    }

    fn replace(&mut self, wheel: Arc<FileWheel>, nav: Navigation) {
        self.menu = Arc::clone(&wheel.menu);
        self.session
            .replace_snapshot(self.id, Arc::clone(&self.menu));
        self.wheel = Some(wheel);
        self.nav = nav;
        self.changed();
    }

    fn enter(&mut self, wheel: Arc<FileWheel>, point: Point, remember: bool) {
        let mut nav = Navigation::new(point);
        nav.set_rotation(wheel.menu.interaction.geometry.rotation_radians);
        nav.fit_menu(&wheel.menu.menu);
        let size = self.local(self.display.width, self.display.height);
        nav.set_bounds(size.x, size.y);
        nav.set_gesture_enabled(self.drag.is_some() && !wheel.paths.is_empty());
        if self.drag.is_some()
            && (nav.origin().x - point.x).hypot(nav.origin().y - point.y)
                >= marking_ring_radius(wheel.menu.menu.items.len(), false) * 0.5
        {
            nav.require_neutral_entry();
        }
        if remember && let Some(previous) = self.wheel.take() {
            self.previous.push((previous, self.nav.clone()));
        }
        self.replace(wheel, nav);
        self.pointer = Some(point);
    }

    pub(super) fn back(&mut self) -> Decision {
        if self.nav.path().is_empty() {
            if let Some((previous, nav)) = self.previous.pop() {
                self.replace(previous, nav);
                return Decision::Continue;
            }
            return Decision::Cancel;
        }
        let _ = self.nav.ascend(&self.menu.menu);
        self.changed();
        Decision::Continue
    }

    pub(super) fn confirm(&mut self, at: Option<Point>) -> Decision {
        let Some(index) = self.nav.selected_index() else {
            return Decision::Continue;
        };
        if let Some(wheel) = self
            .wheel
            .as_ref()
            .and_then(|w| w.choices.get(index))
            .cloned()
        {
            self.enter(wheel, at.unwrap_or_else(|| self.nav.origin()), true);
            return Decision::Continue;
        }
        if self
            .nav
            .selected_item(&self.menu.menu)
            .is_some_and(MenuItem::is_leaf)
        {
            return Decision::Choose;
        }
        let result = if let Some(point) = at {
            self.nav.activate_at(&self.menu.menu, point)
        } else {
            self.nav.activate_selected(&self.menu.menu)
        };
        if result.is_err() {
            return Decision::Cancel;
        }
        self.changed();
        self.pointer = at;
        Decision::Continue
    }

    pub(super) fn select(&mut self, index: usize) {
        self.pointer = None;
        let _ = self.nav.select_index(&self.menu.menu, index);
        self.dirty = true;
    }

    pub(super) fn cycle(&mut self, forward: bool) -> Decision {
        self.pointer = None;
        let _ = if forward {
            self.nav.select_next(&self.menu.menu)
        } else {
            self.nav.select_previous(&self.menu.menu)
        };
        self.dirty = true;
        Decision::Continue
    }

    fn shortcut(&mut self, key: ItemShortcut) -> Decision {
        if let Some(index) = self
            .nav
            .current_ring(&self.menu.menu)
            .and_then(|items| items.iter().position(|item| item.shortcut() == Some(key)))
        {
            self.select(index);
            return self.confirm(None);
        }
        Decision::Continue
    }

    pub(super) fn release_target(&self) -> Decision {
        if self.nav.selected_index().is_none()
            && self
                .pointer
                .is_some_and(|p| self.menu.center_hit(&self.nav, p).is_some())
        {
            Decision::Center
        } else {
            Decision::Choose
        }
    }

    fn motion(&mut self, point: Point, click: bool) -> Decision {
        if click
            && self
                .nav
                .parents()
                .last()
                .is_some_and(|p| (p.x - point.x).hypot(p.y - point.y) < 36.8)
        {
            return self.back();
        }
        if click && self.menu.center_hit(&self.nav, point).is_some() {
            return Decision::Center;
        }
        let radius = self.radius();
        let mut geom = self.menu.interaction.geometry;
        geom.dead_zone_px = radius * 0.5;
        let Ok(update) = self.nav.update_at(
            &self.menu.menu,
            point,
            geom,
            radius * 1.25,
            self.started.elapsed(),
        ) else {
            return Decision::Cancel;
        };
        self.dirty = true;
        if matches!(
            update.transition,
            NavigationTransition::Descended { .. } | NavigationTransition::Ascended { .. }
        ) {
            self.changed();
            self.pointer = Some(point);
            if matches!(update.transition, NavigationTransition::Ascended { .. }) {
                self.pressed = false;
            }
            return Decision::Continue;
        }
        self.pointer = Some(point);
        let center = self.nav.origin();
        let distance = (center.x - point.x).hypot(center.y - point.y);
        if distance >= radius
            && self.drag.is_some()
            && self.wheel.as_ref().is_some_and(|w| !w.choices.is_empty())
        {
            return self.confirm(Some(point));
        }
        if click {
            if distance < radius * 0.5 {
                return self.back();
            }
            if distance >= radius {
                return self.confirm(Some(point));
            }
        }
        if self.drag.is_none()
            && !self.menu.behavior.click_required
            && !self.menu.behavior.release_to_activate
            && self.nav.hover_selected()
        {
            return Decision::Choose;
        }
        Decision::Continue
    }

    pub(super) fn input(&mut self, event: Input) -> Decision {
        match event {
            Input::Cancel | Input::Key(0x1b) => Decision::Cancel,
            _ if self.drag.is_some() => Decision::Continue,
            Input::Blur => Decision::Cancel,
            Input::Back | Input::Key(8) => self.back(),
            Input::Key(0x25 | 0x26) => self.cycle(false),
            Input::Key(0x27 | 0x28) => self.cycle(true),
            Input::Key(0x0d) => self.confirm(None),
            Input::Key(0x5b | 0x5c) => self.shortcut(ItemShortcut::Super),
            Input::Key(key @ 0x70..=0x87) => self.shortcut(ItemShortcut::Function(
                u8::try_from(key - 0x6f).unwrap_or_default(),
            )),
            Input::Character(key @ '0'..='9') => {
                self.select(if key == '0' {
                    9
                } else {
                    (key as usize) - ('1' as usize)
                });
                Decision::Continue
            }
            Input::Character(key) if !key.is_whitespace() => {
                self.shortcut(ItemShortcut::Character(key.to_ascii_lowercase()))
            }
            Input::Motion(x, y) => self.motion(self.local(x, y), false),
            Input::Press(x, y) => {
                self.pressed = true;
                self.nav
                    .set_gesture_enabled(!self.menu.behavior.click_required);
                self.motion(self.local(x, y), false)
            }
            Input::Release(x, y) if self.pressed => {
                self.pressed = false;
                let decision = self.motion(self.local(x, y), true);
                self.nav.set_gesture_enabled(
                    self.hold_key.is_some() && !self.menu.behavior.click_required,
                );
                decision
            }
            _ => Decision::Continue,
        }
    }

    pub(super) fn awaiting_files(&self) -> bool {
        self.drag.as_ref().is_some_and(|drag| drag.files.is_none())
    }

    fn drag_events(&mut self) -> Decision {
        if self.awaiting_files() && self.started.elapsed() >= super::FILE_OFFER_TIMEOUT {
            return Decision::Cancel;
        }
        let Some(drag) = self.drag.as_ref() else {
            return Decision::Continue;
        };
        for event in drag.target.drain() {
            let Some(drag) = self.drag.as_mut() else {
                return Decision::Cancel;
            };
            match event {
                Event::Left => return Decision::Cancel,
                Event::Enter(files, x, y) => {
                    let Some(wheel) =
                        route(&self.library.config, drag.requested.as_deref(), &files)
                    else {
                        return Decision::Cancel;
                    };
                    drag.files = Some(files);
                    self.previous.clear();
                    self.enter(
                        wheel,
                        self.local(x - self.display.x, y - self.display.y),
                        false,
                    );
                }
                Event::Move(x, y) => {
                    self.motion(self.local(x - self.display.x, y - self.display.y), false);
                }
                Event::Drop(files, x, y) => {
                    if drag.files.as_deref() != Some(&files) {
                        return Decision::Cancel;
                    }
                    let point = self.local(x - self.display.x, y - self.display.y);
                    if self.menu.center_hit(&self.nav, point).is_some() {
                        return Decision::Center;
                    }
                    self.motion(point, false);
                    return if self
                        .nav
                        .selected_item(&self.menu.menu)
                        .is_some_and(MenuItem::is_leaf)
                    {
                        Decision::Choose
                    } else {
                        Decision::Cancel
                    };
                }
            }
        }
        Decision::Continue
    }

    pub(super) fn release_shortcut(&mut self) -> Decision {
        self.hold_key = None;
        self.nav.set_gesture_enabled(false);
        let sticky = Duration::from_millis(u64::from(self.menu.interaction.sticky_tap_ms));
        if !self.menu.behavior.release_to_activate
            && (self.menu.behavior.click_required
                || self.menu.behavior.hover
                || self.started.elapsed() <= sticky)
        {
            Decision::Continue
        } else {
            self.release_target()
        }
    }

    pub(super) fn tick(&mut self) -> Decision {
        if let decision @ (Decision::Choose | Decision::Center | Decision::Cancel) =
            self.drag_events()
        {
            return decision;
        }
        if let Some((point, due)) = self.nav.pause()
            && self.started.elapsed() >= due
        {
            return self.motion(point, false);
        }
        Decision::Continue
    }
}
