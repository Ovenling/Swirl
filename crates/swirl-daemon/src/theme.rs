//! Validated themes. Pie supplies equal angular cells; activation thresholds are independent.

use egui::Color32;
use serde::{Deserialize, Serialize};

/// Built-in visual directions; Classic preserves the original connected circles.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum Preset {
    #[default]
    Classic,
    Round,
    Hex,
    Donut,
    Pie,
    Clean,
}

/// Placement of item names. Side labels face outward and use text-sized icons.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum Labels {
    Center,
    Below,
    Side,
    None,
}

/// Immutable visual settings retained by every menu snapshot across reloads.
#[derive(Clone, Debug, PartialEq)]
pub struct Theme {
    pub(crate) preset: Preset,
    pub(crate) labels: Labels,
    pub(crate) colors: Palette,
    pub(crate) gradients: Gradients,
    pub(crate) item_radius: f32,
    pub(crate) center_radius: f32,
    pub(crate) icon_size: f32,
    pub(crate) label_size: f32,
    pub(crate) label_width: f32,
    pub(crate) label_gap: f32,
    pub(crate) border_width: f32,
    pub(crate) selected_border_width: f32,
    pub(crate) connections: bool,
    pub(crate) shadows: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Palette {
    pub(crate) background: Color32,
    pub(crate) item: Color32,
    pub(crate) border: Color32,
    pub(crate) selected_item: Color32,
    pub(crate) selected_border: Color32,
    pub(crate) text: Color32,
    pub(crate) selected_text: Color32,
    pub(crate) icon: Color32,
    pub(crate) selected_icon: Color32,
    pub(crate) center: Color32,
    pub(crate) center_border: Color32,
    pub(crate) connector: Color32,
    pub(crate) shadow: Color32,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub struct RawColors {
    pub background: Option<String>,
    pub item: Option<String>,
    pub border: Option<String>,
    pub selected_item: Option<String>,
    pub selected_border: Option<String>,
    pub text: Option<String>,
    pub selected_text: Option<String>,
    pub icon: Option<String>,
    pub selected_icon: Option<String>,
    pub center: Option<String>,
    pub center_border: Option<String>,
    pub connector: Option<String>,
    pub shadow: Option<String>,
}

/// Coordinate axes used by gradient origins and directions.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum GradientSpace {
    /// Inline points right; block points down.
    #[default]
    Screen,
    /// Inline points away from the menu center; block points clockwise.
    Item,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct GradientOrigin {
    pub inline: f32,
    pub block: f32,
}

impl Default for GradientOrigin {
    fn default() -> Self {
        Self {
            inline: 0.5,
            block: 0.5,
        }
    }
}

/// A two-stop fill, optionally positioned in rotating item coordinates.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(tag = "type", rename_all = "camelCase", deny_unknown_fields)]
pub enum RawGradient {
    /// Use the palette fill even when the global theme defines a gradient.
    Solid {},
    Linear {
        from: String,
        to: String,
        #[serde(default)]
        angle: f32,
        #[serde(default)]
        space: GradientSpace,
        #[serde(default)]
        origin: Option<GradientOrigin>,
    },
    Radial {
        from: String,
        to: String,
        #[serde(default)]
        space: GradientSpace,
        #[serde(default)]
        origin: Option<GradientOrigin>,
    },
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub struct RawGradients {
    pub background: Option<RawGradient>,
    pub item: Option<RawGradient>,
    pub selected_item: Option<RawGradient>,
    pub center: Option<RawGradient>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Gradient {
    pub from: Color32,
    pub to: Color32,
    /// None means radial; Some is a clockwise angle from the inline axis.
    pub angle: Option<f32>,
    pub space: GradientSpace,
    pub origin: Option<GradientOrigin>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Gradients {
    pub background: Option<Gradient>,
    pub item: Option<Gradient>,
    pub selected_item: Option<Gradient>,
    pub center: Option<Gradient>,
}

impl RawGradient {
    fn resolve(&self) -> Option<Gradient> {
        let (from, to, angle, space, origin) = match self {
            Self::Linear {
                from,
                to,
                angle,
                space,
                origin,
            } if angle.is_finite() && (0.0..=360.0).contains(angle) => {
                (from, to, Some(*angle), *space, *origin)
            }
            Self::Radial {
                from,
                to,
                space,
                origin,
            } => (from, to, None, *space, *origin),
            Self::Solid {} | Self::Linear { .. } => return None,
        };
        if origin.is_some_and(|point| {
            [point.inline, point.block]
                .into_iter()
                .any(|value| !value.is_finite() || !(0.0..=1.0).contains(&value))
        }) {
            return None;
        }
        Some(Gradient {
            from: parse_color(from)?,
            to: parse_color(to)?,
            angle,
            space,
            origin,
        })
    }
}

impl RawGradients {
    fn resolve(&self) -> Result<Gradients, &'static str> {
        let resolve = |value: &Option<RawGradient>, field| {
            value
                .as_ref()
                .filter(|value| !matches!(value, RawGradient::Solid {}))
                .map(|value| value.resolve().ok_or(field))
                .transpose()
        };
        Ok(Gradients {
            background: resolve(&self.background, "gradients.background")?,
            item: resolve(&self.item, "gradients.item")?,
            selected_item: resolve(&self.selected_item, "gradients.selected_item")?,
            center: resolve(&self.center, "gradients.center")?,
        })
    }

    fn with_fallback(&self, base: &Self) -> Self {
        Self {
            background: self.background.clone().or_else(|| base.background.clone()),
            item: self.item.clone().or_else(|| base.item.clone()),
            selected_item: self
                .selected_item
                .clone()
                .or_else(|| base.selected_item.clone()),
            center: self.center.clone().or_else(|| base.center.clone()),
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub struct RawTheme {
    pub preset: Option<Preset>,
    pub labels: Option<Labels>,
    pub colors: RawColors,
    pub gradients: RawGradients,
    pub item_radius: Option<f32>,
    pub center_radius: Option<f32>,
    pub icon_size: Option<f32>,
    pub label_size: Option<f32>,
    pub label_width: Option<f32>,
    pub label_gap: Option<f32>,
    pub border_width: Option<f32>,
    pub selected_border_width: Option<f32>,
    pub connections: Option<bool>,
    pub shadows: Option<bool>,
}

impl Default for Theme {
    fn default() -> Self {
        RawTheme::default().resolve().expect("valid built-in theme")
    }
}

impl Theme {
    pub(crate) fn item_layout(&self) -> swirl_core::layout::ItemLayout {
        if self.preset == Preset::Pie {
            swirl_core::layout::ItemLayout::Equal
        } else {
            swirl_core::layout::ItemLayout::Directional
        }
    }
}

impl RawTheme {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self == &Self::default()
    }

    /// Overlay explicit menu values on the global settings before applying preset defaults.
    #[must_use]
    pub fn with_fallback(&self, base: &Self) -> Self {
        Self {
            preset: self.preset.or(base.preset),
            labels: self.labels.or(base.labels),
            colors: self.colors.with_fallback(&base.colors),
            gradients: self.gradients.with_fallback(&base.gradients),
            item_radius: self.item_radius.or(base.item_radius),
            center_radius: self.center_radius.or(base.center_radius),
            icon_size: self.icon_size.or(base.icon_size),
            label_size: self.label_size.or(base.label_size),
            label_width: self.label_width.or(base.label_width),
            label_gap: self.label_gap.or(base.label_gap),
            border_width: self.border_width.or(base.border_width),
            selected_border_width: self.selected_border_width.or(base.selected_border_width),
            connections: self.connections.or(base.connections),
            shadows: self.shadows.or(base.shadows),
        }
    }

    #[must_use]
    pub fn preset(&self) -> Preset {
        self.preset.unwrap_or_default()
    }

    #[must_use]
    pub fn label_placement(&self) -> Labels {
        self.labels.unwrap_or(if self.preset() == Preset::Classic {
            Labels::Center
        } else {
            Labels::Below
        })
    }

    #[must_use]
    pub fn default_item_radius(&self) -> f32 {
        match (self.preset(), self.label_placement()) {
            (Preset::Round, Labels::Side) => 20.0,
            (Preset::Hex, Labels::Side) => 26.0,
            (Preset::Hex, _) => 40.0,
            _ => 32.0,
        }
    }

    #[must_use]
    pub fn default_icon_size(&self) -> f32 {
        if self.label_placement() == Labels::Side {
            self.label_size.unwrap_or(13.0)
        } else if self.preset() == Preset::Classic {
            self.item_radius
                .unwrap_or_else(|| self.default_item_radius())
                * 1.15
        } else {
            28.0
        }
    }

    /// Effective preset colors for editors, without applying user overrides.
    /// # Panics
    /// Panics if the built-in palette contains an invalid color.
    #[must_use]
    pub fn preset_colors(&self) -> RawColors {
        let palette = RawColors::default()
            .resolve(
                self.preset() == Preset::Classic,
                self.preset() == Preset::Clean,
            )
            .expect("built-in palette is valid");
        let hex = |color: Color32| {
            let [r, g, b, a] = color.to_srgba_unmultiplied();
            Some(format!("#{r:02x}{g:02x}{b:02x}{a:02x}"))
        };
        RawColors {
            background: hex(palette.background),
            item: hex(palette.item),
            border: hex(palette.border),
            selected_item: hex(palette.selected_item),
            selected_border: hex(palette.selected_border),
            text: hex(palette.text),
            selected_text: hex(palette.selected_text),
            icon: hex(palette.icon),
            selected_icon: hex(palette.selected_icon),
            center: hex(palette.center),
            center_border: hex(palette.center_border),
            connector: hex(palette.connector),
            shadow: hex(palette.shadow),
        }
    }

    pub(crate) fn resolve(&self) -> Result<Theme, &'static str> {
        let preset = self.preset();
        let classic = preset == Preset::Classic;
        let clean = preset == Preset::Clean;
        let labels = self.label_placement();
        let label_size = dimension(self.label_size, 13.0, 8.0, 24.0, "label_size")?;
        let item_radius = dimension(
            self.item_radius,
            self.default_item_radius(),
            16.0,
            64.0,
            "item_radius",
        )?;
        let theme = Theme {
            preset,
            labels,
            colors: self.colors.resolve(classic, clean)?,
            gradients: self.gradients.resolve()?,
            item_radius,
            center_radius: dimension(
                self.center_radius,
                if classic { 44.0 } else { 18.0 },
                8.0,
                56.0,
                "center_radius",
            )?,
            icon_size: dimension(
                self.icon_size,
                self.default_icon_size(),
                8.0,
                64.0,
                "icon_size",
            )?,
            label_size,
            label_width: dimension(self.label_width, 96.0, 32.0, 240.0, "label_width")?,
            label_gap: dimension(self.label_gap, 8.0, 0.0, 32.0, "label_gap")?,
            border_width: dimension(self.border_width, 1.0, 0.0, 6.0, "border_width")?,
            selected_border_width: dimension(
                self.selected_border_width,
                2.5,
                0.0,
                8.0,
                "selected_border_width",
            )?,
            connections: self.connections.unwrap_or(classic),
            shadows: self.shadows.unwrap_or(classic),
        };
        if !clean && theme.icon_size > item_radius * 1.8 {
            return Err("icon_size exceeds the item diameter");
        }
        Ok(theme)
    }
}

fn dimension(
    value: Option<f32>,
    default: f32,
    min: f32,
    max: f32,
    field: &'static str,
) -> Result<f32, &'static str> {
    let value = value.unwrap_or(default);
    if value.is_finite() && (min..=max).contains(&value) {
        Ok(value)
    } else {
        Err(field)
    }
}

fn rgba([r, g, b, a]: [u8; 4]) -> Color32 {
    Color32::from_rgba_unmultiplied(r, g, b, a)
}

impl RawColors {
    #[must_use]
    pub fn with_fallback(&self, base: &Self) -> Self {
        let fallback = |value: &Option<String>, default: &Option<String>| {
            value.as_ref().or(default.as_ref()).cloned()
        };
        Self {
            background: fallback(&self.background, &base.background),
            item: fallback(&self.item, &base.item),
            border: fallback(&self.border, &base.border),
            selected_item: fallback(&self.selected_item, &base.selected_item),
            selected_border: fallback(&self.selected_border, &base.selected_border),
            text: fallback(&self.text, &base.text),
            selected_text: fallback(&self.selected_text, &base.selected_text),
            icon: fallback(&self.icon, &base.icon),
            selected_icon: fallback(&self.selected_icon, &base.selected_icon),
            center: fallback(&self.center, &base.center),
            center_border: fallback(&self.center_border, &base.center_border),
            connector: fallback(&self.connector, &base.connector),
            shadow: fallback(&self.shadow, &base.shadow),
        }
    }

    fn resolve(&self, classic: bool, clean: bool) -> Result<Palette, &'static str> {
        let parse = |value: &Option<String>, default, field| {
            value
                .as_deref()
                .map_or(Ok(rgba(default)), |value| parse_color(value).ok_or(field))
        };
        let text = if classic {
            [242, 246, 255, 255]
        } else {
            [215, 229, 250, 255]
        };
        Ok(Palette {
            background: parse(&self.background, [0, 0, 0, 0], "colors.background")?,
            item: parse(&self.item, [28, 34, 50, 240], "colors.item")?,
            border: parse(&self.border, [96, 115, 150, 180], "colors.border")?,
            selected_item: parse(
                &self.selected_item,
                [65, 111, 177, 250],
                "colors.selected_item",
            )?,
            selected_border: parse(
                &self.selected_border,
                [156, 198, 255, 255],
                "colors.selected_border",
            )?,
            text: parse(&self.text, text, "colors.text")?,
            selected_text: parse(
                &self.selected_text,
                if classic { text } else { [156, 198, 255, 255] },
                "colors.selected_text",
            )?,
            icon: parse(
                &self.icon,
                if classic { [255; 4] } else { text },
                "colors.icon",
            )?,
            selected_icon: parse(
                &self.selected_icon,
                if clean {
                    [156, 198, 255, 255]
                } else if classic {
                    [255; 4]
                } else {
                    text
                },
                "colors.selected_icon",
            )?,
            center: parse(&self.center, [18, 22, 32, 240], "colors.center")?,
            center_border: parse(
                &self.center_border,
                if classic {
                    [160, 185, 225, 235]
                } else {
                    [96, 115, 150, 180]
                },
                "colors.center_border",
            )?,
            connector: parse(&self.connector, [110, 135, 175, 180], "colors.connector")?,
            shadow: parse(&self.shadow, [0, 0, 0, 75], "colors.shadow")?,
        })
    }
}

fn parse_color(value: &str) -> Option<Color32> {
    if !matches!(value.len(), 7 | 9)
        || !value.starts_with('#')
        || !value.as_bytes()[1..].iter().all(u8::is_ascii_hexdigit)
    {
        return None;
    }
    let mut channels = [255; 4];
    for (channel, hex) in channels
        .iter_mut()
        .zip(value.as_bytes()[1..].chunks_exact(2))
    {
        *channel = u8::from_str_radix(std::str::from_utf8(hex).ok()?, 16).ok()?;
    }
    Some(rgba(channels))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn color_alpha_is_unmultiplied_and_invalid_input_is_rejected() {
        assert_eq!(parse_color("#416fb180"), Some(rgba([65, 111, 177, 128])));
        assert_eq!(parse_color("#ABCDEF"), Some(rgba([171, 205, 239, 255])));
        for invalid in [
            "#abc",
            "red",
            "#fffffff",
            "#000000gg",
            "#éffffff",
            "#ffffffff ",
        ] {
            assert_eq!(parse_color(invalid), None);
        }
    }

    #[test]
    fn obsolete_preset_is_rejected_and_pie_round_trips() {
        assert!(toml::from_str::<RawTheme>(r#"preset = "rays""#).is_err());
        let raw: RawTheme = toml::from_str(r#"preset = "pie""#).unwrap();
        assert_eq!(raw.preset(), Preset::Pie);
        assert_eq!(
            raw.resolve().unwrap().item_layout(),
            swirl_core::layout::ItemLayout::Equal
        );
        assert!(toml::to_string(&raw).unwrap().contains(r#"preset = "pie""#));
    }

    #[test]
    fn presets_keep_interaction_out_of_visual_configuration() {
        for preset in [
            Preset::Classic,
            Preset::Round,
            Preset::Hex,
            Preset::Donut,
            Preset::Pie,
            Preset::Clean,
        ] {
            let theme = RawTheme {
                preset: Some(preset),
                ..Default::default()
            }
            .resolve()
            .unwrap();
            assert_eq!(theme.connections, preset == Preset::Classic);
            assert_eq!(theme.shadows, preset == Preset::Classic);
            assert_eq!(theme.colors.background, Color32::TRANSPARENT);
        }
        let side = RawTheme {
            labels: Some(Labels::Side),
            label_size: Some(17.0),
            ..Default::default()
        }
        .resolve()
        .unwrap();
        assert_eq!(side.icon_size.to_bits(), side.label_size.to_bits());
    }

    #[test]
    fn malformed_sizes_and_palette_reject_the_whole_theme() {
        for size in [f32::NAN, f32::INFINITY, -1.0, 65.0] {
            assert!(
                RawTheme {
                    item_radius: Some(size),
                    ..Default::default()
                }
                .resolve()
                .is_err()
            );
        }
        let mut raw = RawTheme::default();
        raw.colors.text = Some("private-invalid-color".into());
        assert_eq!(raw.resolve().unwrap_err(), "colors.text");
    }
}
