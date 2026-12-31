//! Screen conditions are normalized to one output, even when they match every output.
use super::{EditorApp, Icon};
use crate::document::DataPath;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
    mpsc::{self, Receiver, TryRecvError},
};
use swirl_daemon::conditions::ScreenRegion;

mod picker;
#[cfg(unix)]
mod wayland;
#[cfg(windows)]
mod windows;
#[cfg(unix)]
mod x11;

const PRESETS: [(&str, [f64; 4]); 5] = [
    ("Whole screen", [0., 0., 1., 1.]),
    ("Left half", [0., 0., 0.5, 1.]),
    ("Right half", [0.5, 0., 0.5, 1.]),
    ("Top half", [0., 0., 1., 0.5]),
    ("Bottom half", [0., 0.5, 1., 0.5]),
];

fn whole_screen() -> ScreenRegion {
    ScreenRegion {
        x: 0.,
        y: 0.,
        width: 1.,
        height: 1.,
        output: None,
    }
}

#[cfg(unix)]
fn wayland_session() -> bool {
    std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty())
}

fn monitors() -> Result<Vec<String>, String> {
    #[cfg(unix)]
    if wayland_session() {
        wayland::monitors()
    } else {
        x11::monitors()
    }
    #[cfg(windows)]
    windows::monitors()
}

fn select(output: Option<&str>, cancel: &AtomicBool) -> picker::Result {
    #[cfg(unix)]
    if wayland_session() {
        wayland::select(output, cancel)
    } else {
        x11::select(output, cancel)
    }
    #[cfg(windows)]
    windows::select(output, cancel)
}

fn worker<T: Send + 'static>(
    ctx: &egui::Context,
    work: impl FnOnce() -> T + Send + 'static,
) -> Receiver<T> {
    let (tx, rx) = mpsc::channel();
    let ctx = ctx.clone();
    std::thread::spawn(move || {
        let _ = tx.send(work());
        ctx.request_repaint();
    });
    rx
}

struct Pending {
    menu: usize,
    original: ScreenRegion,
    cancel: Arc<AtomicBool>,
    result: Receiver<picker::Result>,
}

impl Drop for Pending {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
    }
}

#[derive(Default)]
pub(super) struct ScreenArea {
    pub(super) monitors: Vec<String>,
    discovery: Option<Receiver<Result<Vec<String>, String>>>,
    discovery_error: Option<String>,
    pending: Option<Pending>,
}

impl ScreenArea {
    pub(super) fn picking(&self) -> bool {
        self.pending.is_some()
    }

    pub(super) fn monitor_selector(
        &mut self,
        ui: &mut egui::Ui,
        region: &mut Option<ScreenRegion>,
    ) {
        if let Some(rx) = &self.discovery {
            match rx.try_recv() {
                Ok(Ok(mut names)) if !names.is_empty() => {
                    names.sort();
                    names.dedup();
                    self.monitors = names;
                    self.discovery_error = None;
                    self.discovery = None;
                }
                Err(TryRecvError::Empty) => {}
                _ => {
                    self.monitors.clear();
                    self.discovery_error = Some("Couldn’t list connected monitors".into());
                    self.discovery = None;
                }
            }
        }
        let current = region.as_ref().and_then(|r| r.output.as_deref());
        let mut chosen = current;
        let label = ui.label("Monitor");
        let combo = egui::ComboBox::from_id_salt("screen-monitor")
            .icon(ovenling_ui::chevron)
            .selected_text(current.unwrap_or("Any monitor"))
            .width(ui.available_width())
            .truncate()
            .show_ui(ui, |ui| {
                ui.selectable_value(&mut chosen, None, "Any monitor");
                for name in &self.monitors {
                    ui.selectable_value(&mut chosen, Some(name.as_str()), name);
                }
                if let Some(name) = current
                    && !self.monitors.iter().any(|m| m == name)
                {
                    ui.add_enabled(
                        false,
                        egui::Label::new(format!("{name} (unavailable)")).truncate(),
                    );
                }
                if let Some(error) = &self.discovery_error {
                    ui.colored_label(ui.visuals().error_fg_color, error);
                }
            })
            .response
            .labelled_by(label.id);
        if !cfg!(test)
            && self.discovery.is_none()
            && (combo.clicked() || (self.monitors.is_empty() && self.discovery_error.is_none()))
        {
            self.discovery = Some(worker(ui.ctx(), monitors));
        }
        if current != chosen {
            let output = chosen.map(str::to_owned);
            region.get_or_insert_with(whole_screen).output = output;
        }
    }

    pub(super) fn fields(
        &mut self,
        ui: &mut egui::Ui,
        menu: usize,
        region: &mut Option<ScreenRegion>,
    ) {
        let mut enabled = region.is_some();
        if super::settings_switch(ui, &mut enabled, "Screen area").changed() {
            *region = enabled.then(whole_screen);
        }
        // A monitor alone is a valid whole-screen condition.
        self.monitor_selector(ui, region);
        let id = ui.make_persistent_id(("custom-area", menu));
        let Some(r) = region else {
            ui.data_mut(|d| d.remove::<bool>(id));
            return;
        };
        let preset = PRESETS.iter().position(|(_, v)| {
            v.map(f64::to_bits) == [r.x, r.y, r.width, r.height].map(f64::to_bits)
        });
        // Selecting Custom can start at an exact preset. Keep the fields open until
        // the user explicitly picks a preset, even if they type a preset's values.
        let custom = ui.data(|d| d.get_temp::<bool>(id)).unwrap_or(false);
        let selected = preset.filter(|_| !custom);
        let mut next = selected;
        let label = ui.label("Area");
        egui::ComboBox::from_id_salt("screen-area-preset")
            .icon(ovenling_ui::chevron)
            .selected_text(selected.map_or("Custom area", |i| PRESETS[i].0))
            .height(6. * (ovenling_ui::CONTROL_HEIGHT + ui.spacing().item_spacing.y))
            .width(ui.available_width())
            .show_ui(ui, |ui| {
                for (i, (name, _)) in PRESETS.iter().enumerate() {
                    ui.selectable_value(&mut next, Some(i), *name);
                }
                ui.selectable_value(&mut next, None, "Custom area");
            })
            .response
            .labelled_by(label.id);
        if custom != next.is_none() {
            ui.data_mut(|d| d.insert_temp(id, next.is_none()));
        }
        if let Some(i) = next {
            if next != selected {
                [r.x, r.y, r.width, r.height] = PRESETS[i].1;
            }
        } else {
            if ui
                .add(Icon::Fit.button("Select on screen"))
                .on_hover_text("Drag a rectangle on the screen. Escape or right-click cancels.")
                .clicked()
                && !self.picking()
            {
                let cancel = Arc::new(AtomicBool::new(false));
                let token = cancel.clone();
                let output = r.output.clone();
                self.pending = Some(Pending {
                    menu,
                    original: r.clone(),
                    cancel,
                    result: worker(ui.ctx(), move || select(output.as_deref(), &token)),
                });
            }
            for (label, value) in [
                ("Left", &mut r.x),
                ("Top", &mut r.y),
                ("Width", &mut r.width),
                ("Height", &mut r.height),
            ] {
                ui.horizontal(|ui| {
                    ui.label(label);
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let mut percent = *value * 100.;
                        if ovenling_ui::number(ui, 126., label, &mut percent, 0.0..=100.0, 1., "%")
                            .response()
                            .changed()
                        {
                            *value = percent / 100.;
                        }
                    });
                });
            }
            if next != selected {
                // A preset may be at the bottom of a short inspector when it expands.
                ui.scroll_to_cursor(None);
            }
        }
    }
}

impl EditorApp {
    pub(super) fn area_picker(&mut self, ctx: &egui::Context) {
        let Some(pending) = &self.screen_area.pending else {
            return;
        };
        let result = match pending.result.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Disconnected) => Err("Screen picker stopped unexpectedly".into()),
            Err(TryRecvError::Empty) => {
                // Block edits behind the native picker without covering the desktop
                // with a second dialog or dimming the editor twice.
                let modal = egui::Modal::new("screen-picker".into())
                    .backdrop_color(egui::Color32::TRANSPARENT)
                    .frame(egui::Frame::NONE)
                    .show(ctx, |_| {});
                if modal.should_close() {
                    self.screen_area.pending = None;
                }
                return;
            }
        };
        let Some(pending) = self.screen_area.pending.take() else {
            return;
        };
        match result {
            Ok(Some([x, y, width, height])) => {
                let path = DataPath::menu(pending.menu)
                    .field("when")
                    .field("screenRegion");
                let current = self
                    .document
                    .config
                    .raw
                    .menus
                    .get(pending.menu)
                    .and_then(|m| m.when.as_ref())
                    .and_then(|c| c.screen_region.as_ref());
                if current == Some(&pending.original) {
                    let area = ScreenRegion {
                        x,
                        y,
                        width,
                        height,
                        output: pending.original.output.clone(),
                    };
                    self.document.finish_group();
                    self.queue_set(path, &area);
                }
            }
            Ok(None) => {}
            Err(error) => self.report_error(format!("Couldn’t select screen area. {error}")),
        }
        ctx.request_repaint();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::document::Document;
    use swirl_daemon::conditions::Conditions;

    #[test]
    fn picker_result_preserves_filters_and_undoes_as_one_edit() {
        let ctx = egui::Context::default();
        let mut app = EditorApp::create(&ctx, None);
        app.document = Document::new_menu();
        let original = ScreenRegion {
            output: Some("DP-2".into()),
            ..whole_screen()
        };
        app.document.config.raw.menus[0].when = Some(Conditions {
            application: Some("org.example.*".into()),
            screen_region: Some(original.clone()),
            window_title: None,
        });
        let before = app.document.config.raw.clone();
        let finish = |app: &mut EditorApp, selection| {
            let (tx, result) = mpsc::channel();
            app.screen_area.pending = Some(Pending {
                menu: 0,
                original: original.clone(),
                cancel: Arc::default(),
                result,
            });
            tx.send(Ok(selection)).unwrap();
            app.area_picker(&ctx);
            app.apply_queued_edits(&ctx);
            assert!(!app.screen_area.picking());
        };
        finish(&mut app, None);
        assert!(!app.document.can_undo());
        finish(&mut app, Some([0.125, 0.25, 0.5, 0.625]));
        let saved = Document::from_source(&app.document.source().unwrap()).unwrap();
        let filter = saved.config.raw.menus[0].when.as_ref().unwrap();
        assert_eq!(filter.application.as_deref(), Some("org.example.*"));
        assert_eq!(
            filter.screen_region,
            Some(ScreenRegion {
                x: 0.125,
                y: 0.25,
                width: 0.5,
                height: 0.625,
                output: Some("DP-2".into())
            })
        );
        // A delayed event for a superseded rectangle cannot replace this one.
        finish(&mut app, Some([0., 0., 1., 1.]));
        assert_eq!(app.document.config.raw, saved.config.raw);
        app.undo(false);
        assert_eq!(app.document.config.raw, before);
        assert!(!app.document.can_undo());
    }
}
