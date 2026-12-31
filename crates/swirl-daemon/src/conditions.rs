//! Open-time menu matching against fresh compositor state.

use serde::{Deserialize, Serialize};

use crate::hyprland::{ActiveWindow, PointerSnapshot};

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Conditions {
    pub application: Option<String>,
    pub window_title: Option<String>,
    pub screen_region: Option<ScreenRegion>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ScreenRegion {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
    pub output: Option<String>,
}

impl Conditions {
    #[must_use]
    pub fn valid(&self) -> bool {
        (self.application.is_some() || self.window_title.is_some() || self.screen_region.is_some())
            && [&self.application, &self.window_title]
                .into_iter()
                .flatten()
                .all(|pattern| !pattern.is_empty() && pattern.len() <= 512)
            && self.screen_region.as_ref().is_none_or(|r| {
                [r.x, r.y, r.width, r.height]
                    .into_iter()
                    .all(f64::is_finite)
                    && r.x >= 0.0
                    && r.y >= 0.0
                    && r.width > 0.0
                    && r.height > 0.0
                    && r.x + r.width <= 1.0
                    && r.y + r.height <= 1.0
                    && r.output
                        .as_ref()
                        .is_none_or(|s| !s.is_empty() && s.len() <= 512)
            })
    }

    #[must_use]
    pub fn needs_window(&self) -> bool {
        self.application.is_some() || self.window_title.is_some()
    }

    #[must_use]
    pub fn matches(&self, window: Option<&ActiveWindow>, pointer: &PointerSnapshot) -> bool {
        self.application.as_ref().is_none_or(|pattern| {
            window.is_some_and(|w| !w.class.is_empty() && glob(pattern, &w.class))
        }) && self.window_title.as_ref().is_none_or(|pattern| {
            window.is_some_and(|w| !w.class.is_empty() && glob(pattern, &w.title))
        }) && self.screen_region.as_ref().is_none_or(|r| {
            let x = pointer.local.x / pointer.monitor.logical_size.width;
            let y = pointer.local.y / pointer.monitor.logical_size.height;
            r.output
                .as_ref()
                .is_none_or(|name| name == &pointer.monitor.name)
                && x >= r.x
                && y >= r.y
                && x < r.x + r.width
                && y < r.y + r.height
        })
    }
}

// Whole-string, case-sensitive Unicode glob, bounded pattern and linear memory.
fn glob(pattern: &str, value: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let mut states = vec![false; pattern.len() + 1];
    states[0] = true;
    for i in 0..pattern.len() {
        states[i + 1] = states[i] && pattern[i] == '*';
    }
    for ch in value.chars() {
        let mut previous = states[0];
        states[0] = false;
        for (i, token) in pattern.iter().enumerate() {
            let old = states[i + 1];
            states[i + 1] = if *token == '*' {
                states[i] || old
            } else {
                previous && (*token == '?' || *token == ch)
            };
            previous = old;
        }
    }
    states[pattern.len()]
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn obsolete_condition_spellings_are_rejected_in_toml() {
        for key in ["window_title", "screen_region"] {
            let value = if key == "window_title" {
                "'*docs*'"
            } else {
                "{x=0,y=0,width=1,height=1}"
            };
            assert!(toml::from_str::<Conditions>(&format!("{key} = {value}")).is_err());
        }
        assert!(
            toml::from_str::<Conditions>("windowTitle = '*docs*'")
                .unwrap()
                .valid()
        );
    }

    pub(crate) fn pointer(x: f64, y: f64) -> PointerSnapshot {
        use crate::hyprland::{
            CursorPosition, LogicalSize, Monitor, OutputTransform, PhysicalSize,
        };
        use swirl_core::geometry::Point;
        PointerSnapshot {
            global: Point::new(x - 1920.0, y),
            local: Point::new(x, y),
            monitor: Monitor {
                id: 1,
                name: "DP-1".into(),
                position: CursorPosition { x: -1920.0, y: 0.0 },
                physical_size: PhysicalSize {
                    width: 3840,
                    height: 2160,
                },
                logical_size: LogicalSize {
                    width: 1920.0,
                    height: 1080.0,
                },
                scale: 2.0,
                transform: OutputTransform::Normal,
                focused: true,
                disabled: false,
            },
        }
    }

    #[test]
    fn combines_window_and_monitor_local_region_without_cached_context() {
        let c = Conditions {
            application: Some("firefox*".into()),
            window_title: Some("*Docs*".into()),
            screen_region: Some(ScreenRegion {
                x: 0.0,
                y: 0.0,
                width: 0.5,
                height: 1.0,
                output: Some("DP-1".into()),
            }),
        };
        let mut window = ActiveWindow {
            class: "firefox".into(),
            title: "Docs — Browser".into(),
            ..Default::default()
        };
        assert!(c.matches(Some(&window), &pointer(0.0, 0.0)));
        assert!(c.matches(Some(&window), &pointer(959.0, 1079.0)));
        assert!(!c.matches(Some(&window), &pointer(960.0, 500.0)));
        assert!(!c.matches(Some(&window), &pointer(-1.0, 500.0)));
        assert!(!c.matches(None, &pointer(500.0, 500.0)));
        window.title = "Other".into();
        assert!(!c.matches(Some(&window), &pointer(500.0, 500.0)));
        window.title = "Docs".into();
        window.class = "kitty".into();
        assert!(!c.matches(Some(&window), &pointer(500.0, 500.0)));
        window.class = "firefox".into();
        let mut other = pointer(500.0, 500.0);
        other.monitor.name = "DP-2".into();
        assert!(!c.matches(Some(&window), &other));
    }

    #[test]
    fn patterns_are_anchored_case_sensitive_and_unicode_aware() {
        for (pattern, value, expected) in [
            ("firefox", "firefox", true),
            ("firefox", "Firefox", false),
            ("firefox", "org.firefox", false),
            ("*firefox*", "org.firefox.App", true),
            ("?é*", "界é title", true),
            ("*ab?c", "ababxc", true),
            ("*ab?c", "ababx", false),
            ("**", "", true),
        ] {
            assert_eq!(glob(pattern, value), expected, "{pattern}: {value}");
        }
    }

    #[test]
    fn reject_empty_and_invalid_regions() {
        assert!(!Conditions::default().valid());
        let mut c = Conditions {
            screen_region: Some(ScreenRegion {
                x: 0.5,
                y: 0.0,
                width: 0.5,
                height: 1.0,
                output: None,
            }),
            ..Default::default()
        };
        assert!(c.valid());
        for width in [0.0, -1.0, 0.51, f64::NAN, f64::INFINITY] {
            c.screen_region.as_mut().unwrap().width = width;
            assert!(!c.valid());
        }
    }
}
