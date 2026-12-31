use std::sync::Arc;

use swirl_core::geometry::{GeometryConfig, Point, select_sector};
use swirl_core::menu::{Action, Menu, MenuItem};
use swirl_core::session::{Selection, Session, SessionEffect, SessionEvent, SessionPhase};

fn example_menu() -> Arc<Menu> {
    Arc::new(Menu::new(
        "main",
        vec![
            MenuItem::leaf(
                "terminal",
                "Terminal",
                Action::exec(["foot", "--working-directory", "/tmp"]),
            ),
            MenuItem::leaf("browser", "Browser", Action::exec(["firefox"])),
            MenuItem::leaf("files", "Files", Action::exec(["nautilus"])),
            MenuItem::leaf("editor", "Editor", Action::exec(["code"])),
        ],
    ))
}

#[test]
fn press_steer_release_trace_executes_only_after_hide_confirmation() {
    let menu = example_menu();
    menu.validate().expect("the fixture menu is valid");
    let mut session = Session::new();

    let effects = session.handle(SessionEvent::Pressed {
        invocation_id: 42,
        config_snapshot: Arc::clone(&menu),
    });
    assert!(matches!(
        effects.as_slice(),
        [SessionEffect::Show {
            invocation_id: 42,
            ..
        }]
    ));
    assert_eq!(session.phase(), SessionPhase::Opening);

    assert!(
        session
            .handle(SessionEvent::FirstFramePresented { invocation_id: 42 })
            .is_empty()
    );
    assert_eq!(session.phase(), SessionPhase::Tracking);

    let sector = select_sector(
        Point::new(500.0, 500.0),
        Point::new(600.0, 500.0),
        menu.items.len(),
        None,
        GeometryConfig::default(),
    )
    .expect("the trace has valid geometry")
    .expect("the pointer is outside the dead zone");
    let selected_id = menu.items[sector].id().to_owned();

    assert!(
        session
            .handle(SessionEvent::SelectionChanged {
                invocation_id: 42,
                selection: Selection::Leaf {
                    item_id: selected_id.clone(),
                },
            })
            .is_empty()
    );

    let release_effects = session.handle(SessionEvent::Released { invocation_id: 42 });
    assert_eq!(
        release_effects,
        vec![SessionEffect::Hide { invocation_id: 42 }]
    );
    assert_eq!(session.phase(), SessionPhase::Hiding);

    let hidden_effects = session.handle(SessionEvent::OverlayHidden { invocation_id: 42 });
    assert_eq!(hidden_effects.len(), 1);
    match &hidden_effects[0] {
        SessionEffect::Execute {
            invocation_id,
            config_snapshot,
            leaf_id,
        } => {
            assert_eq!(*invocation_id, 42);
            assert_eq!(leaf_id, &selected_id);
            assert!(Arc::ptr_eq(config_snapshot, &menu));
        }
        SessionEffect::Show { .. } | SessionEffect::Hide { .. } => {
            panic!("hide confirmation must authorize the selected leaf")
        }
    }
    assert_eq!(session.phase(), SessionPhase::Idle);
}

#[test]
fn neutral_release_trace_never_emits_an_execute_effect() {
    let menu = example_menu();
    let mut session = Session::new();
    let invocation_id = 7;

    session.handle(SessionEvent::Pressed {
        invocation_id,
        config_snapshot: Arc::clone(&menu),
    });
    session.handle(SessionEvent::FirstFramePresented { invocation_id });

    let sector = select_sector(
        Point::new(100.0, 100.0),
        Point::new(110.0, 100.0),
        menu.items.len(),
        None,
        GeometryConfig::default(),
    )
    .expect("the trace has valid geometry");
    assert_eq!(sector, None);

    let release_effects = session.handle(SessionEvent::Released { invocation_id });
    assert_eq!(release_effects, vec![SessionEffect::Hide { invocation_id }]);
    assert!(
        session
            .handle(SessionEvent::OverlayHidden { invocation_id })
            .is_empty()
    );
    assert_eq!(session.phase(), SessionPhase::Idle);
}
