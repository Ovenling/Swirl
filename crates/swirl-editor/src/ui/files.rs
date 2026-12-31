use super::EditorApp;
use crate::{document::Document, storage};
use egui::Frame;

impl EditorApp {
    pub(super) fn load_library(&mut self) {
        let result = swirl_daemon::config::config_path()
            .map_err(|e| e.to_string())
            .and_then(|path| self.read_library(path, false));
        if let Err(error) = result {
            self.report_error(error);
        }
    }

    fn read_library(&mut self, path: std::path::PathBuf, reload: bool) -> Result<(), String> {
        let root = path.parent().ok_or("Invalid config directory")?;
        let library = swirl_daemon::menu_store::load(root)?;
        let document = if library.raw.menus.is_empty() {
            let mut document = Document::new_menu();
            document.config.raw.theme = library.raw.theme.clone();
            document.config.raw.interaction = library.raw.interaction;
            document.checkpoint(true);
            document
        } else {
            Document::from_raw(library.raw.clone())?
        };
        // Stage all layers before replacing any unsaved edits.
        let keys = if self.global_keys.is_some() || ovenling_hotkeys::supported() {
            match swirl_daemon::global_shortcuts::Draft::load(root) {
                Ok(keys) => Some(keys),
                Err(error) if reload => return Err(error),
                Err(error) => {
                    self.report_error(error);
                    None
                }
            }
        } else {
            None
        };
        if reload {
            let valid = document.config.validate().map_err(|e| e.to_string())?;
            if let Some(keys) = &keys {
                keys.source(&valid)?;
            }
            self.settings_page = None;
            self.settings_snapshot = None;
            self.settings_history = ovenling_ui::History::default();
            self.navigation = super::navigation::Navigation::default();
            self.global_recorder.close();
            self.preview.reset();
            self.tree_filter.clear();
            self.editing_conditions = None;
            self.choose(super::Selection::default());
            self.error = None;
            self.save_failure = None;
            self.error_details = false;
        }
        self.document = document;
        self.global_keys = keys;
        self.path = Some(path);
        self.library = Some(library);
        self.status = "Loaded TOML menus".into();
        self.revalidate();
        Ok(())
    }

    pub(super) fn can_discard(&self) -> bool {
        self.document.modified()
            || self
                .global_keys
                .as_ref()
                .is_some_and(swirl_daemon::global_shortcuts::Draft::dirty)
    }

    pub(super) fn discard_editor(&mut self) {
        // Restore the in-memory checkpoint. Disk changes still go through conflict detection.
        self.document.discard();
        if let Some(keys) = &mut self.global_keys {
            keys.discard();
        }
        if self.selection.menu >= self.document.config.raw.menus.len()
            || (!self.selection.items.is_empty()
                && self.selection.item(&self.document.config.raw).is_none())
        {
            self.choose(super::Selection::default());
        }
        self.editing_conditions = None;
        self.error = None;
        self.save_failure = None;
        self.revalidate();
        self.status = "Changes discarded".into();
    }

    fn save_error(&mut self, error: storage::SaveError, title: &'static str) {
        self.error_details = false;
        self.save_failure = None;
        if matches!(error, storage::SaveError::Conflict) {
            self.pending = Some(super::Pending::Conflict);
        } else {
            self.save_failure = Some(super::errors::SaveFailure::new(title, error));
        }
    }

    pub(super) fn save(&mut self) -> bool {
        if self.validation.is_some() {
            return false;
        }
        let Some(library) = &self.library else {
            self.report_error(
                "Could not load the menu library. Fix the files and restart the editor.".into(),
            );
            return false;
        };
        let Some(root) = self.path.as_ref().and_then(|p| p.parent()) else {
            return false;
        };
        let shortcut_source = if let Some(draft) = self.global_keys.as_ref().filter(|d| d.dirty()) {
            // Catch a known shortcut conflict before publishing any menu edits.
            // try_save checks again before replacing the shortcut file.
            if let Err(error) =
                storage::check_expected(&root.join("shortcuts.toml"), draft.expected.as_deref())
            {
                self.save_error(error, "Couldn’t save shortcuts");
                return false;
            }
            match self
                .document
                .config
                .validate()
                .map_err(|e| e.to_string())
                .and_then(|valid| draft.source(&valid))
            {
                Ok(source) => Some(source),
                Err(error) => {
                    self.save_failure = None;
                    self.report_error(error);
                    return false;
                }
            }
        } else {
            None
        };
        match storage::try_save_library(root, &self.document.config.raw, library) {
            Ok(library) => {
                self.library = Some(library);
                self.document.checkpoint(false);
                if let (Some(draft), Some(source)) = (&mut self.global_keys, shortcut_source) {
                    if let Err(error) = storage::try_save(
                        &root.join("shortcuts.toml"),
                        &source,
                        draft.expected.as_deref(),
                    ) {
                        self.save_error(error, "Menus saved, but shortcuts couldn’t be saved");
                        return false;
                    }
                    draft.mark_saved(source);
                }
                self.error = None;
                self.save_failure = None;
                self.error_details = false;
                self.status = "Saved TOML menus".into();
                self.feedback = Some("Changes saved");
                if self.settings_page.is_some() {
                    self.checkpoint_settings();
                }
                true
            }
            Err(e) => {
                self.save_error(e, "Couldn’t save menus");
                false
            }
        }
    }
    pub(super) fn file_windows(&mut self, ctx: &egui::Context) {
        if matches!(self.pending, Some(super::Pending::Conflict)) {
            self.conflict_dialog(ctx);
        } else if let Some(super::Pending::Close) = self.pending {
            let frame = Frame::popup(&ctx.style()).inner_margin(20).corner_radius(8);
            let modal = egui::Modal::new(egui::Id::new("unsaved-changes"))
                .frame(frame)
                .show(ctx, |ui| {
                    use ovenling_ui::Decision;
                    match ovenling_ui::unsaved(ui, self.validation.as_deref(), false, false).choice
                    {
                        Some(Decision::Discard) => self.confirm_close(ctx),
                        Some(Decision::Apply) => {
                            self.pending = None;
                            if self.save() {
                                self.confirm_close(ctx);
                            }
                        }
                        Some(Decision::KeepEditing) => self.pending = None,
                        _ => {}
                    }
                });
            if modal.should_close() {
                self.pending = None;
            }
        }
    }

    fn conflict_dialog(&mut self, ctx: &egui::Context) {
        let modal = egui::Modal::new("disk-conflict".into())
            .frame(Frame::popup(&ctx.style()).inner_margin(24).corner_radius(8))
            .show(ctx, |ui| {
                ui.set_width(440_f32.min(ctx.content_rect().width() - 64.));
                ui.horizontal(|ui| {
                    ui.label(super::Icon::Warning.text().color(ovenling_ui::ACCENT));
                    ui.heading("Files changed on disk");
                });
                ui.add_space(10.);
                ui.label("Reloading menus and shortcuts will discard all your unsaved changes.");
                ui.add_space(18.);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .add(
                            egui::Button::new(
                                egui::RichText::new("Keep editing").color(egui::Color32::BLACK),
                            )
                            .fill(ovenling_ui::ACCENT),
                        )
                        .clicked()
                    {
                        self.pending = None;
                    }
                    if ui.button("Reload from disk").clicked() {
                        self.pending = None;
                        if let Some(path) = self.path.clone()
                            && let Err(error) = self.read_library(path, true)
                        {
                            self.report_error(format!(
                                "Couldn’t reload. Your edits are intact. {error}"
                            ));
                        }
                    }
                });
            });
        if modal.should_close() {
            self.pending = None;
        }
    }
}
