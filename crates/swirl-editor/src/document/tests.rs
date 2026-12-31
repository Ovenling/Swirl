use super::*;

fn label() -> DataPath {
    DataPath::menu(0).field("items").index(0).field("label")
}

#[test]
fn pie_layout_preserves_angle_requests_through_save_and_theme_changes() {
    use swirl_core::layout::ItemLayout;
    use swirl_daemon::theme::Preset;
    let mut doc = Document::new_menu();
    let path = DataPath::menu(0).field("items").index(0).field("angle");
    doc.apply(vec![Edit::set(path, &273.25).unwrap()], None)
        .unwrap();
    let mut theme = doc.config.raw.theme.clone();
    theme.preset = Some(Preset::Pie);
    doc.apply(
        vec![Edit::set(DataPath::default().field("theme"), &theme).unwrap()],
        None,
    )
    .unwrap();
    let source = doc.source().unwrap();
    let reopened = Document::from_source(&source).unwrap();
    assert_eq!(reopened.config.raw.menus[0].items[0].angle, Some(273.25));
    assert_eq!(
        reopened
            .config
            .validate()
            .unwrap()
            .default_menu()
            .menu
            .layout,
        ItemLayout::Equal
    );
    doc.undo().unwrap();
    assert_eq!(
        doc.config.validate().unwrap().default_menu().menu.layout,
        ItemLayout::Directional
    );
    assert_eq!(doc.config.raw.menus[0].items[0].angle, Some(273.25));
    doc.redo().unwrap();
    assert_eq!(doc.source().unwrap(), source);
}

#[test]
fn transparent_colors_and_gradients_save_reopen_and_undo() {
    use swirl_daemon::theme::{GradientOrigin, GradientSpace, RawGradient};
    let mut doc = Document::new_menu();
    let original = doc.source().unwrap();
    let mut theme = doc.config.raw.theme.clone();
    theme.colors.icon = Some("#abcdef40".into());
    theme.gradients.item = Some(RawGradient::Linear {
        from: "#ff000080".into(),
        to: "#00ff0000".into(),
        angle: 125.0,
        space: GradientSpace::Item,
        origin: Some(GradientOrigin {
            inline: 0.25,
            block: 0.75,
        }),
    });
    theme.gradients.selected_item = Some(RawGradient::Radial {
        from: "#abcdef".into(),
        to: "#12345633".into(),
        space: GradientSpace::Item,
        origin: Some(GradientOrigin {
            inline: 0.7,
            block: 0.2,
        }),
    });
    doc.apply(
        vec![Edit::set(DataPath::default().field("theme"), &theme).unwrap()],
        None,
    )
    .unwrap();
    doc.config.validate().unwrap();
    let source = doc.source().unwrap();
    let reopened = Document::from_source(&source).unwrap();
    reopened.config.validate().unwrap();
    assert_eq!(reopened.config.raw.theme, theme);
    assert_eq!(source, reopened.source().unwrap());
    doc.undo().unwrap();
    assert_eq!(doc.source().unwrap(), original);
    doc.redo().unwrap();
    assert_eq!(doc.source().unwrap(), source);
}

#[test]
fn edit_reopen_undo_redo_and_manual_edits_preserve_source() {
    let mut doc = Document::from_source(NEW_CONFIG).unwrap();
    assert!(!doc.dirty());
    doc.apply(
        vec![Edit::set(label(), &"New 🌿 \"label\"\n").unwrap()],
        None,
    )
    .unwrap();
    let source = doc.source().unwrap();
    assert!(source.contains(NEW_CONFIG));
    let reopened = Document::from_source(&source).unwrap();
    assert_eq!(source, reopened.source().unwrap());
    assert_eq!(
        reopened.config.raw.menus[0].items[0].label,
        "New 🌿 \"label\"\n"
    );
    // Semantic validation rejects a multi-line label but the draft stays editable.
    assert!(doc.config.validate().is_err());
    doc.undo().unwrap();
    assert_eq!(doc.source().unwrap(), NEW_CONFIG);
    doc.redo().unwrap();
    assert_eq!(doc.source().unwrap(), source);
    let manual = source.replace("-- Visual edits", "-- My hand edit\n-- Visual edits");
    let mut doc = Document::from_source(&manual).unwrap();
    doc.apply(vec![Edit::set(label(), &"Working label").unwrap()], None)
        .unwrap();
    assert!(doc.source().unwrap().contains("-- My hand edit"));
    doc.config.validate().unwrap();
}

#[test]
fn callbacks_factories_and_upvalues_survive_duplication_and_metadata_edits() {
    let source = include_str!("../../../../examples/config.example.lua");
    let mut doc = Document::from_source(source).unwrap();
    let item = doc.config.raw.menus[0].items[2].clone();
    let path = DataPath::menu(0).field("items").index(2);
    doc.apply(
        vec![Edit::Duplicate {
            path: path.clone(),
            ids: doc.duplicate_ids(&item),
        }],
        None,
    )
    .unwrap();
    doc.apply(
        vec![
            Edit::set(path.field("label"), &"My callback").unwrap(),
            Edit::set(DataPath::menu(1).field("label"), &"Generated").unwrap(),
        ],
        None,
    )
    .unwrap();
    assert!(matches!(
        doc.config.raw.menus[0].items[3].action,
        Some(RawAction::Callback { .. })
    ));
    assert!(doc.config.dynamic_menus.contains("contextual"));
    assert!(doc.source().unwrap().contains("local private_browser"));
    doc.config.validate().unwrap();
}

#[test]
fn move_uses_table_identity_and_rejects_cycles() {
    let mut doc =
        Document::from_source(include_str!("../../../../examples/config.example.lua")).unwrap();
    let root = DataPath::menu(0).field("items");
    doc.apply(
        vec![Edit::Move {
            path: root.index(0).field("children").index(0),
            parent: root.clone(),
            index: 0,
        }],
        None,
    )
    .unwrap();
    assert_eq!(doc.config.raw.menus[0].items[0].id, "browser");
    let source = doc.source().unwrap();
    assert!(
        doc.apply(
            vec![Edit::Move {
                path: root.index(1),
                parent: root.index(1).field("children"),
                index: 0
            }],
            None
        )
        .is_err()
    );
    assert_eq!(doc.source().unwrap(), source);
    doc.config.validate().unwrap();
}

#[test]
fn all_actions_roundtrip_and_drafts_can_be_fixed() {
    use swirl_daemon::config::RawInputStep;
    let mut doc = Document::from_source(NEW_CONFIG).unwrap();
    let path = DataPath::menu(0).field("items").index(0).field("action");
    for action in [
        RawAction::Hotkey {
            keys: "Ctrl+a".into(),
        },
        RawAction::Paste {
            text: "a\n\r\t\0\u{001b}9🐈".into(),
            keys: "Ctrl+v".into(),
        },
        RawAction::DesktopEntry {
            id: "firefox.desktop".into(),
        },
        RawAction::Open {
            target: "https://example.org".into(),
        },
        RawAction::Macro {
            steps: vec![
                RawInputStep::KeyDown { key: "Ctrl".into() },
                RawInputStep::Hotkey { keys: "a".into() },
                RawInputStep::KeyUp { key: "Ctrl".into() },
                RawInputStep::Delay { ms: 50 },
                RawInputStep::Paste {
                    text: "hello".into(),
                    keys: "Ctrl+v".into(),
                },
            ],
        },
    ] {
        doc.apply(vec![Edit::set(path.clone(), &action).unwrap()], None)
            .unwrap();
        assert_eq!(
            doc.config.raw.menus[0].items[0].action,
            Some(action.clone())
        );
        if matches!(action, RawAction::Paste { ref text, .. } if text.contains('\0')) {
            assert!(doc.config.validate().is_err());
        } else {
            doc.config.validate().unwrap();
        }
    }
    let item = new_item("folder".into(), true);
    doc.apply(
        vec![Edit::Insert {
            parent: DataPath::menu(0).field("items"),
            index: 3,
            value: literal(&item).unwrap(),
        }],
        None,
    )
    .unwrap();
    assert!(doc.config.validate().is_err());
    doc.apply(
        vec![Edit::Insert {
            parent: DataPath::menu(0).field("items").index(3).field("children"),
            index: 0,
            value: literal(&new_item("child".into(), false)).unwrap(),
        }],
        None,
    )
    .unwrap();
    doc.config.validate().unwrap();
}

#[test]
fn bounded_sandbox_and_failed_transactions_leave_document_intact() {
    assert!(Document::from_source("while true do end").is_err());
    assert!(Document::from_source("os.execute('true')").is_err());
    assert!(
        Document::from_source(
            r"
        local s = require('swirl.v1')
        local item = { id='loop', label='Loop' }
        item.children = {item}
        return s.config({default_menu='main',menus={{id='main',label='Main',items={item}}}})
    "
        )
        .is_err()
    );
    let mut doc = Document::from_source(NEW_CONFIG).unwrap();
    assert!(
        doc.apply(
            vec![Edit::set(DataPath::menu(0).field("items"), &42).unwrap()],
            None
        )
        .is_err()
    );
    assert!(!doc.dirty());
    assert!(!doc.can_undo());
    for n in 0..1000 {
        doc.apply(
            vec![Edit::set(label(), &format!("Label {n}")).unwrap()],
            Some("label".into()),
        )
        .unwrap();
    }
    assert!(doc.source().unwrap().len() < 5000);
    doc.undo().unwrap();
    assert_eq!(doc.source().unwrap(), NEW_CONFIG);
}

#[test]
fn dense_preview_fits_all_nodes_and_uses_the_production_renderer() {
    use std::sync::Arc;
    use swirl_daemon::{icon_catalog::IconCatalog, overlay::preview::PreviewRenderer};
    let mut config = Document::new_menu().config;
    config.raw.menus[0].items = (0..32)
        .map(|i| new_item(format!("item-{i}"), false))
        .collect();
    let config = config.validate().unwrap();
    let icons = Arc::new(IconCatalog::prepare(&config));
    let mut renderer = PreviewRenderer::new().unwrap();
    let preview = renderer
        .render(&config.default_menu(), &icons, &[], Some(0), 1)
        .unwrap();
    assert_eq!(preview.centers.len(), 32);
    let size = f32::from(preview.logical_size);
    for center in &preview.centers {
        assert!(center.x > 32.0 && center.x < size - 32.0);
        assert!(center.y > 32.0 && center.y < size - 32.0);
    }
    assert!(preview.image.pixels.iter().any(|pixel| pixel.a() > 0));
}
