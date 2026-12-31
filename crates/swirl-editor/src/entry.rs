//! Entry point shared by all editor launchers.
/// Run the editor.
///
/// # Errors
/// Returns a platform error if the window or its event loop cannot start.
pub fn run() -> Result<(), Box<dyn std::error::Error>> {
    if let Some(arg) = std::env::args_os().nth(1) {
        if arg == "--help" || arg == "-h" {
            let directory = if cfg!(windows) {
                r"%APPDATA%\ing.ovenl.swirl\menus"
            } else {
                "$XDG_CONFIG_HOME/ing.ovenl.swirl/menus/"
            };
            println!("Usage: swirl-editor\n\nEdits TOML menus in {directory}.");
            return Ok(());
        }
        eprintln!("Usage: swirl-editor (configuration files are loaded automatically)");
        std::process::exit(2);
    }
    #[cfg(windows)]
    crate::windows::run()?;
    #[cfg(unix)]
    run_editor()?;
    Ok(())
}

#[cfg(unix)]
fn run_editor() -> eframe::Result {
    // eframe 0.33 exposes a borrowed window handle. Keep an owned display
    // handle for the recorder while the shortcut popup is waiting for a key.
    let event_loop =
        winit::event_loop::EventLoop::<eframe::UserEvent>::with_user_event().build()?;
    let display = event_loop.owned_display_handle();
    let mut app = eframe::create_native(
        "Swirl Menu Editor",
        eframe::NativeOptions {
            renderer: eframe::Renderer::Glow,
            viewport: egui::ViewportBuilder::default()
                .with_app_id("ing.ovenl.swirl.editor")
                .with_inner_size(
                    ovenling_ui::saved_size("Swirl")
                        .unwrap_or(egui::vec2(1440., 1024.))
                        .max(egui::vec2(860., 600.)),
                )
                .with_min_inner_size([860.0, 600.0]),
            ..Default::default()
        },
        Box::new(move |cc| Ok(Box::new(crate::EditorApp::new(cc, None, display)))),
        &event_loop,
    );
    event_loop.run_app(&mut app)?;
    Ok(())
}
