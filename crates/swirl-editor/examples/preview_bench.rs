//! Repeatable preview timings with the normal icon resolver and renderer.
use std::{sync::Arc, time::Instant};
use swirl_daemon::{icon_catalog::IconCatalog, overlay::preview::PreviewRenderer};

fn main() {
    #[cfg(unix)]
    let mut editor = {
        let file = std::env::args()
            .nth(1)
            .unwrap_or_else(|| "examples/config.example.lua".into());
        let source = std::fs::read_to_string(file).unwrap();
        swirl_daemon::script::inspect_for_editor(&source).unwrap()
    };
    #[cfg(windows)]
    let mut editor = {
        let source = std::env::args_os().nth(1).map_or_else(
            || swirl_editor::document::NEW_CONFIG.to_owned(),
            |path| std::fs::read_to_string(path).unwrap(),
        );
        swirl_editor::document::Document::from_source(&source)
            .unwrap()
            .config
    };
    let start = Instant::now();
    let config = editor.validate().unwrap();
    println!("validate_ms={:.3}", start.elapsed().as_secs_f64() * 1000.0);
    let start = Instant::now();
    let icons = Arc::new(IconCatalog::prepare(&config));
    println!("icons_ms={:.3}", start.elapsed().as_secs_f64() * 1000.0);
    let mut renderer = PreviewRenderer::new().unwrap();
    for i in 0..6 {
        let start = Instant::now();
        let frame = renderer
            .render(
                &config.default_menu(),
                &icons,
                &[],
                (i % 2 == 0).then_some(0),
                1,
            )
            .unwrap();
        println!(
            "frame={i} raster_ms={:.3} pixels={}",
            start.elapsed().as_secs_f64() * 1000.0,
            frame.image.pixels.len()
        );
    }
    let ctx = egui::Context::default();
    for i in 0..12 {
        let start = Instant::now();
        editor.raw.menus[0].items[0].angle = Some(f64::from(i * 15));
        let menu = editor.validate().unwrap().default_menu();
        let size = f32::from(
            PreviewRenderer::geometry(&menu, &[], None)
                .unwrap()
                .logical_size,
        );
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::Vec2::splat(size),
            )),
            ..Default::default()
        };
        let output = ctx.run(input, |ctx| {
            renderer
                .paint(
                    &ctx.layer_painter(egui::LayerId::background()),
                    &menu,
                    &icons,
                    &[],
                    (i % 2 == 0).then_some(0),
                    1.0,
                )
                .unwrap();
        });
        std::hint::black_box(ctx.tessellate(output.shapes, 1.0));
        println!(
            "edit={i} native_submit_ms={:.3}",
            start.elapsed().as_secs_f64() * 1000.0
        );
    }
}
