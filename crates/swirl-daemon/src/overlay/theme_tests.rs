//! Exercises actual egui-to-SHM pixels, including snapshot and viewport changes.
#![allow(clippy::cast_possible_truncation, clippy::cast_precision_loss)]

use super::*;
use crate::theme::{Labels, Preset, RawTheme};
use std::fmt::Write as _;

#[test]
fn folder_indicators_change_with_direct_children_but_not_grandchildren() {
    for preset in [
        Preset::Classic,
        Preset::Round,
        Preset::Hex,
        Preset::Donut,
        Preset::Pie,
        Preset::Clean,
    ] {
        let mut config = tests::nested_overlay_config();
        let theme = RawTheme {
            preset: Some(preset),
            labels: Some(Labels::None),
            ..Default::default()
        }
        .resolve()
        .unwrap();
        Arc::make_mut(&mut config.menu).menu.layout = theme.item_layout();
        Arc::make_mut(&mut config.menu).theme = Arc::new(theme);
        let mut renderer = egui_renderer::EguiRenderer::default();
        let first = draw(&mut renderer, &config, scene(&config, None), 2);
        if let MenuItem::Branch { children, .. } =
            &mut Arc::make_mut(&mut config.menu).menu.items[0]
        {
            children.push(MenuItem::leaf(
                "extra",
                "Extra",
                swirl_core::menu::Action::exec(["true"]),
            ));
        }
        let more = draw(&mut renderer, &config, scene(&config, None), 2);
        assert_ne!(
            first, more,
            "direct-child count must change {preset:?} indicators"
        );
        if let MenuItem::Branch { children, .. } =
            &mut Arc::make_mut(&mut config.menu).menu.items[0]
        {
            children[0] = MenuItem::branch(
                "terminal",
                "Terminal",
                vec![MenuItem::leaf(
                    "grandchild",
                    "Grandchild",
                    swirl_core::menu::Action::exec(["true"]),
                )],
            );
        }
        assert_eq!(
            more,
            draw(&mut renderer, &config, scene(&config, None), 2),
            "grandchildren must not change the visible count"
        );
    }
}

#[test]
fn pie_fills_equal_sectors_with_small_gaps_and_a_half_circle_cap() {
    use std::f64::consts::{PI, TAU};
    for count in [1, 2, 3, 5, 16, 32] {
        let mut config = tests::overlay_config(count, 26.0);
        let theme = RawTheme {
            preset: Some(Preset::Pie),
            labels: Some(Labels::None),
            colors: crate::theme::RawColors {
                item: Some("#294c65ff".into()),
                border: Some("#ffffffff".into()),
                icon: Some("#ffffff00".into()),
                ..Default::default()
            },
            ..Default::default()
        }
        .resolve()
        .unwrap();
        Arc::make_mut(&mut config.menu).menu.layout = theme.item_layout();
        Arc::make_mut(&mut config.menu).theme = Arc::new(theme);
        let scene = scene(&config, None);
        let mut renderer = egui_renderer::EguiRenderer::default();
        let pixels = draw(&mut renderer, &config, scene, 2);
        let radius = swirl_core::navigation::marking_ring_radius(count, false);
        let probe = radius.midpoint(26.0);
        let sample = |angle: f64| {
            tests::canvas_pixel(
                &pixels,
                1040,
                ((scene.origin.x + angle.cos() * probe) * 2.0).round() as i32,
                ((scene.origin.y + angle.sin() * probe) * 2.0).round() as i32,
            )
        };
        let step = TAU / count as f64;
        let geometry = preview::PreviewRenderer::geometry(&config.menu, &[], None).unwrap();
        let middle = f64::from(geometry.logical_size) / 2.0;
        let target = |angle: f64| {
            egui::pos2(
                (middle + angle.cos() * probe) as f32,
                (middle + angle.sin() * probe) as f32,
            )
        };
        for index in 0..count {
            for offset in [-0.35, 0.0, 0.35] {
                assert_eq!(
                    geometry.item_at(target(index as f64 * step + offset * step.min(PI))),
                    Some(index)
                );
                assert_eq!(
                    sample(index as f64 * step + offset * step.min(PI)),
                    [0x65, 0x4c, 0x29, 0xff],
                    "missing fill for {count} items"
                );
            }
            if count > 1 {
                assert_eq!(geometry.item_at(target((index as f64 + 0.5) * step)), None);
                assert_eq!(
                    sample((index as f64 + 0.5) * step)[3],
                    0,
                    "gap missing for {count} items"
                );
            }
        }
        assert_eq!(
            geometry.item_at(egui::pos2(middle as f32, middle as f32)),
            None
        );
        if count == 1 {
            assert_eq!(sample(PI)[3], 0, "opposite half must remain empty");
            assert_eq!(geometry.item_at(target(PI)), None);
            for offset in [-90.1_f64, 90.1] {
                assert_eq!(geometry.item_at(target(offset.to_radians())), None);
            }
            // Exercise long shared diagonals, where independently evaluated
            // edge equations could previously leave pinholes in the SHM fill.
            for y in 300..740 {
                for x in 524..740 {
                    let radius = (f64::from(x) - 520.0).hypot(f64::from(y) - 520.0);
                    if (75.0..210.0).contains(&radius) {
                        assert_eq!(
                            tests::canvas_pixel(&pixels, 1040, x, y),
                            [0x65, 0x4c, 0x29, 0xff]
                        );
                    }
                }
            }
        }
        if count <= 5
            && let Ok(directory) = std::env::var("SWIRL_RENDER_FIXTURES")
        {
            tests::save_fixture_png(&directory, &format!("pie-{count}-items"), &pixels, 1040);
        }
    }
}

fn fixture(preset: Preset, labels: Labels) -> OverlayConfig {
    let mut config = tests::overlay_config(6, 26.0);
    let menu = Arc::make_mut(&mut config.menu);
    menu.theme = Arc::new(
        RawTheme {
            preset: Some(preset),
            labels: Some(labels),
            ..Default::default()
        }
        .resolve()
        .unwrap(),
    );
    menu.menu.layout = menu.theme.item_layout();
    menu.label = "Main".into();
    let icon_root = std::env::var("SWIRL_THEME_ICON_ROOT").ok();
    let actions = [
        ("Web", "apps/web-browser-symbolic.svg"),
        ("Files", "places/folder-symbolic.svg"),
        ("Terminal", "apps/utilities-terminal-symbolic.svg"),
        ("Capture", "devices/camera-photo-symbolic.svg"),
        ("Media", "actions/media-playback-start-symbolic.svg"),
        ("Settings", "categories/preferences-system-symbolic.svg"),
    ];
    menu.menu.items = actions
        .iter()
        .enumerate()
        .map(|(index, (label, icon))| {
            let start = if labels == Labels::Side { 300.0 } else { 270.0 };
            MenuItem::leaf_with_icon(
                format!("item-{index}"),
                *label,
                icon_root.as_ref().map_or_else(
                    || "theme-test-unavailable".into(),
                    |root| format!("{root}/{icon}"),
                ),
                swirl_core::menu::Action::exec(["true"]),
            )
            .with_angle(Some(
                swirl_core::menu::ItemAngle::new((start + index as f64 * 60.0) % 360.0).unwrap(),
            ))
        })
        .collect();
    if let Some(root) = icon_root {
        // Use the real bounded icon decoder, without depending on desktop theme lookup.
        let items = actions.iter().enumerate().fold(String::new(), |mut items, (index, (label, icon))| {
            writeln!(items, "[[menus.items]]\nid=\"item-{index}\"\nlabel={label:?}\nicon={:?}\naction={{type=\"exec\",argv=[\"true\"]}}", format!("{root}/{icon}")).unwrap();
            items
        });
        let raw = format!(
            "schemaVersion=1\ndefaultMenu=\"main\"\n[[menus]]\nid=\"main\"\nlabel=\"Main\"\n{items}"
        );
        config.icons = Arc::new(IconCatalog::prepare(
            &crate::config::ValidatedConfig::parse(&raw).unwrap(),
        ));
        assert!(
            config.icons.icon("item-0", 2).is_some(),
            "fixture icons must resolve"
        );
    }
    config
}

fn scene(config: &OverlayConfig, selected: Option<usize>) -> RadialScene {
    RadialScene {
        origin: Point::new(260.0, 260.0),
        item_count: config.ring().unwrap().items.len(),
        dead_zone_px: 26.0,
        selected,
        branch_mask: branch_mask(config.ring().unwrap().items),
        depth: config.path.len(),
        parent: None,
        rotation: 0.0,
    }
}

fn draw(
    renderer: &mut egui_renderer::EguiRenderer,
    config: &OverlayConfig,
    scene: RadialScene,
    scale: i32,
) -> Vec<u8> {
    let prepared = prepare_menu_labels(
        &mut LabelRenderer::from_env().unwrap(),
        &config.menu,
        &config.path,
        scale,
    )
    .unwrap();
    let size = 520 * scale;
    let mut canvas = vec![0; usize::try_from(size * size * 4).unwrap()];
    renderer
        .draw(
            &mut canvas,
            size,
            size,
            scale,
            scene,
            &prepared,
            &config.icons,
        )
        .unwrap();
    canvas
}

#[test]
fn assigned_center_draws_in_every_preset() {
    for preset in [
        Preset::Classic,
        Preset::Round,
        Preset::Clean,
        Preset::Donut,
        Preset::Hex,
        Preset::Pie,
    ] {
        let mut config = fixture(
            preset,
            if preset == Preset::Classic {
                Labels::Center
            } else {
                Labels::Below
            },
        );
        let mut renderer = egui_renderer::EguiRenderer::default();
        let scene = scene(&config, None);
        let before = draw(&mut renderer, &config, scene, 1);
        let menu = &mut Arc::make_mut(&mut config.menu).menu;
        menu.centers.insert(
            menu.id.clone(),
            MenuItem::leaf("center", "Copy", swirl_core::menu::Action::exec(["true"])),
        );
        let after = draw(&mut renderer, &config, scene, 1);
        assert!(before != after, "{preset:?}");
    }
}

#[test]
fn connectors_leave_a_gap_through_visible_captions() {
    let mut config = tests::overlay_config(2, 26.0);
    let menu = Arc::make_mut(&mut config.menu);
    for (item, angle) in menu.menu.items.iter_mut().zip([270.0, 90.0]) {
        *item = item
            .clone()
            .with_angle(swirl_core::menu::ItemAngle::new(angle));
    }
    let mut theme = RawTheme {
        preset: Some(Preset::Round),
        labels: Some(Labels::Below),
        label_gap: Some(24.0),
        connections: Some(true),
        colors: crate::theme::RawColors {
            selected_text: Some("#00ff00".into()),
            selected_border: Some("#ff0000".into()),
            ..Default::default()
        },
        ..Default::default()
    };
    menu.theme = Arc::new(theme.resolve().unwrap());
    menu.menu.layout = menu.theme.item_layout();
    let scene = scene(&config, Some(0));
    let mut renderer = egui_renderer::EguiRenderer::default();

    let with_caption = draw(&mut renderer, &config, scene, 1);
    let glyph_rows: Vec<_> = (125..210)
        .filter(|&y| {
            (215..305).any(|x| {
                let [_, green, red, _] = tests::canvas_pixel(&with_caption, 520, x, y);
                green > 160 && red < 30
            })
        })
        .collect();
    let first = *glyph_rows.first().expect("top caption should be visible");
    let last = *glyph_rows.last().unwrap();
    let red_at = |pixels, y| tests::canvas_pixel(pixels, 520, 260, y)[2];
    assert!(red_at(&with_caption, first - 13) > 175);
    assert!(red_at(&with_caption, last + 13) > 175);
    assert!(
        (first..=last).all(|y| red_at(&with_caption, y) < 30),
        "connector should be absent throughout the caption, including between glyphs"
    );

    theme.labels = Some(Labels::None);
    Arc::make_mut(&mut config.menu).theme = Arc::new(theme.resolve().unwrap());
    let without_caption = draw(&mut renderer, &config, scene, 1);
    assert!(red_at(&without_caption, i32::midpoint(first, last)) > 175);
}

#[test]
fn blocked_below_caption_keeps_lower_item_caption_visible() {
    let mut config = tests::overlay_config(2, 26.0);
    let menu = Arc::make_mut(&mut config.menu);
    for (item, angle) in menu.menu.items.iter_mut().zip([270.0, 90.0]) {
        *item = item
            .clone()
            .with_angle(swirl_core::menu::ItemAngle::new(angle));
    }
    let scene = scene(&config, Some(0));
    let has_selected_caption = |pixels: &[u8]| {
        pixels
            .chunks_exact(4)
            .any(|bgra| bgra[2] > 127 && bgra[1] < 30 && bgra[0] < 30)
    };

    // The bottom item intersects the caption with the default gap and sits
    // between the dragged item and its caption with the wider gap.
    for (item_radius, label_gap, drag_y) in [(None, None, 312.0), (Some(16.0), Some(32.0), 379.0)] {
        let menu = Arc::make_mut(&mut config.menu);
        menu.theme = Arc::new(
            RawTheme {
                preset: Some(Preset::Hex),
                labels: Some(Labels::Below),
                item_radius,
                label_gap,
                colors: crate::theme::RawColors {
                    selected_text: Some("#ff0000".into()),
                    text: Some("#00ff00".into()),
                    ..Default::default()
                },
                ..Default::default()
            }
            .resolve()
            .unwrap(),
        );
        menu.menu.layout = menu.theme.item_layout();
        let mut renderer = egui_renderer::EguiRenderer::default();
        let pixels = draw(&mut renderer, &config, scene, 1);
        assert!(has_selected_caption(&pixels));

        renderer.set_pointer(Some(Point::new(260.0, drag_y)), true);
        let pixels = draw(&mut renderer, &config, scene, 1);
        assert!(
            !has_selected_caption(&pixels),
            "blocked caption should be hidden with label gap {label_gap:?}"
        );
        assert!(
            pixels[400 * 520 * 4..]
                .chunks_exact(4)
                .any(|bgra| bgra[1] > 127 && bgra[2] < 30 && bgra[0] < 30),
            "bottom item's caption should still be visible"
        );
    }
}

#[test]
fn blocked_donut_side_caption_stays_off_the_wheel() {
    use swirl_core::menu::Action;

    let mut config = tests::overlay_config(32, 26.0);
    let menu = Arc::make_mut(&mut config.menu);
    menu.theme = Arc::new(
        RawTheme {
            preset: Some(Preset::Donut),
            labels: Some(Labels::Side),
            item_radius: Some(64.0),
            label_size: Some(24.0),
            label_width: Some(240.0),
            colors: crate::theme::RawColors {
                selected_text: Some("#ff0000".into()),
                ..Default::default()
            },
            ..Default::default()
        }
        .resolve()
        .unwrap(),
    );
    menu.menu.layout = menu.theme.item_layout();
    // A wide caption at twelve o'clock hits the slices to its right.
    menu.menu.items[24] = MenuItem::leaf(
        "item-24",
        "A long label that needs more room alongside its item",
        Action::exec(["true"]),
    );
    let mut scene = scene(&config, Some(24));
    scene.origin = Point::new(260.0, 490.0);
    let mut renderer = egui_renderer::EguiRenderer::default();
    renderer.set_pointer(Some(Point::new(260.0, 106.0)), true);
    let pixels = draw(&mut renderer, &config, scene, 1);
    assert!(
        !pixels
            .chunks_exact(4)
            .any(|bgra| bgra[2] > 127 && bgra[1] < 30 && bgra[0] < 30),
        "blocked side caption should be hidden"
    );
}

#[test]
fn themed_gallery_renders_all_shapes_and_label_modes_without_stale_pixels() {
    for preset in [
        Preset::Classic,
        Preset::Round,
        Preset::Hex,
        Preset::Donut,
        Preset::Pie,
        Preset::Clean,
    ] {
        for labels in [Labels::Center, Labels::Below, Labels::Side, Labels::None] {
            let config = fixture(preset, labels);
            let scene = scene(&config, Some(2));
            let mut renderer = egui_renderer::EguiRenderer::default();
            let actual = draw(&mut renderer, &config, scene, 2);
            let other = draw(
                &mut renderer,
                &config,
                RadialScene {
                    selected: Some(4),
                    ..scene
                },
                2,
            );
            assert_ne!(
                actual, other,
                "selection must be visible for {preset:?}/{labels:?}"
            );
            assert_eq!(
                actual,
                draw(&mut renderer, &config, scene, 2),
                "stale selection or alpha accumulation"
            );
            assert_eq!(tests::canvas_pixel(&actual, 1040, 0, 0), [0; 4]);
            // Separate items and true annuli must not fill the open center hole.
            if !matches!(preset, Preset::Classic | Preset::Pie) {
                assert_eq!(tests::canvas_pixel(&actual, 1040, 610, 610), [0; 4]);
            }
            if let Ok(directory) = std::env::var("SWIRL_RENDER_FIXTURES") {
                tests::save_fixture_png(
                    &directory,
                    &format!("theme-{preset:?}-{labels:?}").to_lowercase(),
                    &actual,
                    1040,
                );
            }
        }
    }
}

#[test]
fn custom_palette_reload_replaces_textures_and_retains_old_snapshot() {
    let old = fixture(Preset::Round, Labels::Side);
    let mut new = old.clone();
    let mut raw = RawTheme {
        preset: Some(Preset::Hex),
        labels: Some(Labels::Below),
        label_size: Some(20.0),
        ..Default::default()
    };
    raw.colors.item = Some("#f0dfaa".into());
    raw.colors.text = Some("#102030".into());
    raw.colors.selected_text = Some("#006060".into());
    Arc::make_mut(&mut new.menu).theme = Arc::new(raw.resolve().unwrap());
    let mut renderer = egui_renderer::EguiRenderer::default();
    let before = draw(&mut renderer, &old, scene(&old, Some(2)), 1);
    let after = draw(&mut renderer, &new, scene(&new, Some(2)), 1);
    assert_ne!(before, after);
    assert_eq!(old.menu.theme.preset, Preset::Round);
    assert_eq!(
        after,
        draw(
            &mut egui_renderer::EguiRenderer::default(),
            &new,
            scene(&new, Some(2)),
            1
        )
    );
    assert_eq!(before, draw(&mut renderer, &old, scene(&old, Some(2)), 1));
    if let Ok(directory) = std::env::var("SWIRL_RENDER_FIXTURES") {
        tests::save_fixture_png(&directory, "theme-custom", &after, 520);
    }
}

#[test]
#[allow(clippy::too_many_lines)] // Keep the incremental preview and SHM comparison in one fixture.
fn native_preview_matches_shm_after_selection_geometry_label_and_gradient_edits() {
    use crate::{
        egui_shm::SoftwarePainter,
        theme::{GradientOrigin, GradientSpace, RawGradient, RawGradients},
    };
    use egui::{Color32, Context, LayerId, RawInput, Rect, ViewportId, pos2, vec2};
    use preview::PreviewRenderer;
    let context = Context::default();
    let mut software = SoftwarePainter::default();
    let mut preview = PreviewRenderer::new().unwrap();
    let mut config = tests::nested_overlay_config();
    let mut theme = RawTheme::default();
    for (step, preset) in [
        Preset::Classic,
        Preset::Round,
        Preset::Hex,
        Preset::Donut,
        Preset::Pie,
        Preset::Clean,
        Preset::Pie,
        Preset::Classic,
    ]
    .into_iter()
    .enumerate()
    {
        theme.preset = Some(preset);
        theme.labels = Some(Labels::Center);
        theme.gradients = RawGradients {
            item: Some(RawGradient::Linear {
                from: "#ff000080".into(),
                to: "#0000ff20".into(),
                angle: ((step * 45) % 360) as f32,
                space: GradientSpace::Item,
                origin: Some(GradientOrigin {
                    inline: 0.1,
                    block: 0.75,
                }),
            }),
            selected_item: Some(RawGradient::Radial {
                from: "#abcdef88".into(),
                to: "#fedcba33".into(),
                space: GradientSpace::Item,
                origin: Some(GradientOrigin {
                    inline: 0.25,
                    block: 0.75,
                }),
            }),
            center: Some(RawGradient::Linear {
                from: "#00000000".into(),
                to: "#ffffff".into(),
                angle: 90.0,
                space: GradientSpace::Screen,
                origin: None,
            }),
            ..Default::default()
        };
        Arc::make_mut(&mut config.menu).theme = Arc::new(theme.resolve().unwrap());
        Arc::make_mut(&mut config.menu).menu.layout = config.menu.theme.item_layout();
        Arc::make_mut(&mut config.menu).menu.items[0] =
            config.menu.menu.items[0].clone().with_angle(Some(
                swirl_core::menu::ItemAngle::new(((step * 40) % 360) as f64).unwrap(),
            ));
        if step == 3 {
            Arc::make_mut(&mut config.menu).label = "Changed menu name".into();
        }
        let path = if step < 4 {
            vec![]
        } else {
            vec!["tools".into()]
        };
        let scale = if step >= 4 { 2 } else { 1 };
        let selected = (step % 3 != 0).then_some(0);
        let expected = preview
            .render(&config.menu, &config.icons, &path, selected, scale)
            .unwrap();
        let side = f32::from(expected.logical_size);
        let mut input = RawInput {
            screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(side, side))),
            ..Default::default()
        };
        input
            .viewports
            .entry(ViewportId::ROOT)
            .or_default()
            .native_pixels_per_point = Some(scale as f32);
        let output = context.run(input, |ctx| {
            preview
                .paint(
                    &ctx.layer_painter(LayerId::background()),
                    &config.menu,
                    &config.icons,
                    &path,
                    selected,
                    scale as f32,
                )
                .unwrap();
        });
        let pixel_size = expected.image.size;
        let mut bytes = vec![0; pixel_size[0] * pixel_size[1] * 4];
        software
            .paint(
                &mut bytes,
                pixel_size,
                scale as f32,
                &context.tessellate(output.shapes, scale as f32),
                &output.textures_delta,
            )
            .unwrap();
        let actual: Vec<_> = bytes
            .chunks_exact(4)
            .map(|p| Color32::from_rgba_premultiplied(p[2], p[1], p[0], p[3]))
            .collect();
        assert_eq!(
            actual, expected.image.pixels,
            "native preview differs for {preset:?}"
        );
    }
}

#[test]
fn themed_nested_drag_and_parent_return_render_across_scales() {
    for preset in [
        Preset::Round,
        Preset::Hex,
        Preset::Donut,
        Preset::Pie,
        Preset::Clean,
    ] {
        let mut config = tests::nested_overlay_config();
        config.path = vec!["tools".into()];
        Arc::make_mut(&mut config.menu).theme = Arc::new(
            RawTheme {
                preset: Some(preset),
                labels: Some(Labels::Side),
                ..Default::default()
            }
            .resolve()
            .unwrap(),
        );
        Arc::make_mut(&mut config.menu).menu.layout = config.menu.theme.item_layout();
        for scale in [1, 2, 3] {
            let mut renderer = egui_renderer::EguiRenderer::default();
            renderer.set_parents(&[Point::new(100.0, 260.0)]);
            let scene = RadialScene {
                parent: Some(Point::new(100.0, 260.0)),
                ..scene(&config, Some(0))
            };
            let still = draw(&mut renderer, &config, scene, scale);
            renderer.set_pointer(Some(Point::new(340.0, 180.0)), true);
            let drag = draw(&mut renderer, &config, scene, scale);
            assert_ne!(still, drag);
            renderer.set_parents(&[]);
            let returned = draw(
                &mut renderer,
                &config,
                RadialScene {
                    origin: Point::new(340.0, 180.0),
                    parent: None,
                    ..scene
                },
                scale,
            );
            assert_ne!(returned, drag);
            if scale == 2
                && let Ok(directory) = std::env::var("SWIRL_RENDER_FIXTURES")
            {
                tests::save_fixture_png(
                    &directory,
                    &format!("theme-{preset:?}-drag").to_lowercase(),
                    &drag,
                    1040,
                );
            }
        }
    }
}

#[test]
fn palette_tints_only_monochrome_icons() {
    let mut config = fixture(Preset::Round, Labels::None);
    let mut raw = RawTheme {
        preset: Some(Preset::Round),
        labels: Some(Labels::None),
        ..Default::default()
    };
    raw.colors.icon = Some("#00ff00".into());
    Arc::make_mut(&mut config.menu).theme = Arc::new(raw.resolve().unwrap());
    config.icons = Arc::new(IconCatalog::for_test([
        (
            ("item-0".into(), 2),
            PreparedIcon::from_premultiplied_bgra(1, 1, vec![255; 4]).unwrap(),
        ),
        (
            ("item-1".into(), 2),
            PreparedIcon::from_premultiplied_bgra(1, 1, vec![0, 0, 255, 255]).unwrap(),
        ),
    ]));
    let canvas = draw(
        &mut egui_renderer::EguiRenderer::default(),
        &config,
        scene(&config, None),
        1,
    );
    assert_eq!(
        tests::canvas_pixel(&canvas, 520, 260, 128),
        [0, 255, 0, 255]
    );
    assert_eq!(
        tests::canvas_pixel(&canvas, 520, 374, 194),
        [0, 0, 255, 255]
    );
    raw.colors.icon = Some("#00ff0080".into());
    raw.colors.item = Some("#00000000".into());
    Arc::make_mut(&mut config.menu).theme = Arc::new(raw.resolve().unwrap());
    let faded = draw(
        &mut egui_renderer::EguiRenderer::default(),
        &config,
        scene(&config, None),
        1,
    );
    assert_eq!(tests::canvas_pixel(&faded, 520, 260, 128), [0, 128, 0, 128]);
    assert_eq!(tests::canvas_pixel(&faded, 520, 374, 194), [0, 0, 128, 128]);
}

#[test]
fn gradient_axes_follow_actual_item_and_back_button_positions() {
    use crate::theme::{GradientSpace, RawGradient};
    let mut config = fixture(Preset::Round, Labels::None);
    let mut theme = RawTheme {
        preset: Some(Preset::Round),
        labels: Some(Labels::None),
        ..Default::default()
    };
    let sample = |bytes: &[u8], center: egui::Pos2, direction: egui::Vec2| {
        let at = |offset| {
            let p = center + direction * offset;
            tests::canvas_pixel(bytes, 520, p.x.round() as i32, p.y.round() as i32)
        };
        let from = at(-22.0);
        let to = at(22.0);
        assert!(
            from[2] > from[0] && to[0] > to[2],
            "gradient must follow the item: {from:?} -> {to:?}"
        );
    };
    for angle in [0.0_f32, 90.0] {
        let gradient = RawGradient::Linear {
            from: "#ff0000".into(),
            to: "#0000ff".into(),
            angle,
            space: GradientSpace::Item,
            origin: None,
        };
        theme.gradients.item = Some(gradient.clone());
        theme.gradients.selected_item = Some(gradient);
        Arc::make_mut(&mut config.menu).theme = Arc::new(theme.resolve().unwrap());
        Arc::make_mut(&mut config.menu).menu.layout = config.menu.theme.item_layout();
        let mut renderer = egui_renderer::EguiRenderer::default();
        let canvas = draw(&mut renderer, &config, scene(&config, None), 1);
        for position in [270.0_f32, 330.0, 30.0, 90.0, 150.0, 210.0] {
            let rotation = egui::emath::Rot2::from_angle(position.to_radians());
            let direction = egui::vec2(
                (position + angle).to_radians().cos(),
                (position + angle).to_radians().sin(),
            );
            sample(
                &canvas,
                egui::pos2(260.0, 260.0) + rotation * egui::vec2(132.0, 0.0),
                direction,
            );
        }
        // The selected item is dragged off its original 270-degree spoke.
        renderer.set_pointer(Some(Point::new(450.0, 300.0)), true);
        let canvas = draw(&mut renderer, &config, scene(&config, Some(0)), 1);
        let rotation = egui::emath::Rot2::from_angle(angle.to_radians());
        sample(
            &canvas,
            egui::pos2(450.0, 300.0),
            rotation * egui::vec2(190.0, 40.0).normalized(),
        );
    }
    theme.gradients.item = Some(RawGradient::Linear {
        from: "#ff0000".into(),
        to: "#0000ff".into(),
        angle: 0.0,
        space: GradientSpace::Item,
        origin: None,
    });
    let mut nested = tests::nested_overlay_config();
    nested.path = vec!["tools".into()];
    Arc::make_mut(&mut nested.menu).theme = Arc::new(theme.resolve().unwrap());
    let mut renderer = egui_renderer::EguiRenderer::default();
    renderer.set_parents(&[Point::new(100.0, 260.0)]);
    let canvas = draw(
        &mut renderer,
        &nested,
        RadialScene {
            parent: Some(Point::new(100.0, 260.0)),
            ..scene(&nested, None)
        },
        1,
    );
    sample(&canvas, egui::pos2(100.0, 260.0), egui::vec2(-1.0, 0.0));
}

#[test]
fn empty_secondary_frames_keep_textures_for_later_visible_content() {
    let mut renderer = egui_renderer::EguiRenderer::default();
    let mut labels = LabelRenderer::from_env().unwrap();
    let mut canvas = vec![0; 520 * 520 * 4];
    for preset in [Preset::Round, Preset::Hex] {
        let config = fixture(preset, Labels::Side);
        let scene = scene(&config, Some(2));
        let prepared = prepare_menu_labels(&mut labels, &config.menu, &[], 1).unwrap();
        let frame = |renderer: &mut egui_renderer::EguiRenderer, x| {
            renderer.frame(
                [520, 520],
                1,
                scene,
                &prepared,
                &config.icons,
                Point::new(x, 0.0),
            )
        };
        for _ in 0..2 {
            let empty = frame(&mut renderer, 1040.0);
            assert!(renderer.skip_empty_frame(&empty).unwrap());
        }
        let visible = frame(&mut renderer, 0.0);
        assert!(!renderer.skip_empty_frame(&visible).unwrap());
        renderer.paint_frame(&mut canvas, visible, None).unwrap();
        let expected = draw(
            &mut egui_renderer::EguiRenderer::default(),
            &config,
            scene,
            1,
        );
        assert!(
            canvas == expected,
            "deferred textures changed {preset:?} pixels"
        );
        let empty = frame(&mut renderer, 1040.0);
        renderer.paint_frame(&mut canvas, empty, None).unwrap();
        assert!(canvas.iter().all(|&byte| byte == 0));
    }
}

#[test]
fn alternating_slots_erase_old_pixels_and_damage_every_visible_change() {
    for (preset, scale) in [(Preset::Round, 1), (Preset::Pie, 2)] {
        let config = fixture(preset, Labels::Side);
        let prepared = prepare_menu_labels(
            &mut LabelRenderer::from_env().unwrap(),
            &config.menu,
            &[],
            scale,
        )
        .unwrap();
        let mut renderer = egui_renderer::EguiRenderer::default();
        let mut reference = egui_renderer::EguiRenderer::default();
        let [w, h] = [720 * scale, 420 * scale];
        let size = [usize::try_from(w).unwrap(), usize::try_from(h).unwrap()];
        let stride = size[0] * 4;
        let mut displayed = vec![0; stride * size[1]];
        let mut expected = displayed.clone();
        let mut slots = [displayed.clone(), displayed.clone()];
        let mut dirty = [DamageRect::default(); 2];
        let mut previous = None;
        // Reuse both slots, including one twice in a row. The center and
        // dragged node cross the edges of the output in opposite directions.
        for (slot, x, pointer) in [
            (0, 350.25, None),
            (1, 190.5, Some(745.0)),
            (0, 634.0, Some(-25.0)),
            (0, 690.0, None),
            (1, -60.0, None),
        ] {
            let scene = RadialScene {
                origin: Point::new(x, 210.5),
                ..scene(&config, Some(2))
            };
            let pointer = pointer.map(|x| Point::new(x, 231.5));
            renderer.set_pointer(pointer, pointer.is_some());
            reference.set_pointer(pointer, pointer.is_some());
            let frame = renderer.frame(
                size,
                scale,
                scene,
                &prepared,
                &config.icons,
                Point::new(0., 0.),
            );
            let damage = renderer
                .paint_frame(&mut slots[slot], frame, Some(dirty[slot]))
                .unwrap();
            if previous.is_none() {
                assert!(
                    damage.width < w,
                    "stationary menu should not cover the output"
                );
            }
            dirty[slot] = damage;
            let changed = union_damage(previous, damage);
            previous = Some(damage);
            for y in changed.y..changed.y + changed.height {
                let start = usize::try_from((y * w + changed.x) * 4).unwrap();
                let end = start + usize::try_from(changed.width).unwrap() * 4;
                displayed[start..end].copy_from_slice(&slots[slot][start..end]);
            }
            reference
                .draw(&mut expected, w, h, scale, scene, &prepared, &config.icons)
                .unwrap();
            assert!(
                slots[slot] == expected,
                "stale pixels on {preset:?} slot {slot}"
            );
            assert!(
                displayed == expected,
                "incomplete damage on {preset:?} slot {slot}"
            );
        }
        for (mut pixels, damage) in slots.into_iter().zip(dirty) {
            damage.clear(&mut pixels, stride);
            assert!(pixels.iter().all(|&byte| byte == 0));
        }
    }
}

#[test]
fn themed_viewports_preserve_global_rendering() {
    for preset in [
        Preset::Round,
        Preset::Hex,
        Preset::Donut,
        Preset::Pie,
        Preset::Clean,
    ] {
        let config = fixture(preset, Labels::Side);
        let scene = scene(&config, Some(2));
        for scale in [1, 2, 3] {
            let global = draw(
                &mut egui_renderer::EguiRenderer::default(),
                &config,
                scene,
                scale,
            );
            let prepared = prepare_menu_labels(
                &mut LabelRenderer::from_env().unwrap(),
                &config.menu,
                &[],
                scale,
            )
            .unwrap();
            let width = 260 * scale;
            let height = 520 * scale;
            let mut cropped = vec![0; usize::try_from(width * height * 4).unwrap()];
            egui_renderer::EguiRenderer::default()
                .draw_viewport(
                    &mut cropped,
                    width,
                    height,
                    scale,
                    scene,
                    &prepared,
                    &config.icons,
                    Point::new(260.0, 0.0),
                )
                .unwrap();
            for row in 0..height {
                let start = usize::try_from((row * width * 2 + width) * 4).unwrap();
                let target = usize::try_from(row * width * 4).unwrap();
                let length = usize::try_from(width * 4).unwrap();
                let max_error = cropped[target..target + length]
                    .iter()
                    .zip(&global[start..start + length])
                    .map(|(actual, expected)| actual.abs_diff(*expected))
                    .max()
                    .unwrap();
                // Integer translation can change tessellation/raster rounding by a
                // channel unit, but must not change coverage or hide any content.
                assert!(
                    max_error <= 3,
                    "viewport seam in {preset:?} at scale {scale}, row {row}: max channel error {max_error}"
                );
            }
        }
    }
}
