//! Always-open appearance overrides. Viewing inherited values never creates an override.
use super::Icon;
use swirl_daemon::theme::{GradientOrigin, GradientSpace, Labels, Preset, RawGradient, RawTheme};

const PRESETS: [(Preset, &str); 6] = [
    (Preset::Classic, "Classic"),
    (Preset::Round, "Round"),
    (Preset::Hex, "Hex"),
    (Preset::Donut, "Donut"),
    (Preset::Pie, "Pie"),
    (Preset::Clean, "Clean"),
];

pub(super) fn basic(ui: &mut egui::Ui, theme: &mut RawTheme, global: Option<&RawTheme>) {
    super::navigation::mark(ui, "Menu style");
    ovenling_ui::heading(ui, "Menu style");
    if let Some(global) = global {
        let name = PRESETS
            .iter()
            .find(|(preset, _)| *preset == global.preset())
            .map_or("Classic", |(_, name)| *name);
        if ui
            .selectable_label(theme.preset.is_none(), format!("Use global style · {name}"))
            .clicked()
        {
            theme.preset = None;
        }
    }
    let preset = theme
        .preset
        .or_else(|| global.and_then(|global| global.preset))
        .unwrap_or_default();
    ui.scope(|ui| {
        ui.spacing_mut().item_spacing = egui::vec2(12.0, 12.0);
        ui.horizontal_wrapped(|ui| {
            for (option, label) in PRESETS {
                if preset_card(ui, option, label, preset == option, 128.0).clicked() {
                    theme.preset = Some(option);
                }
            }
        });
    });
    if preset == Preset::Pie {
        ui.label("Equal sectors, up to 50% each. Custom angles guide the closest fit.");
    }
    let effective = global.map_or_else(|| theme.clone(), |global| theme.with_fallback(global));
    super::navigation::mark(ui, "Item labels");
    let labels = ui.label("Item labels");
    let default_label = if global.is_some() {
        "Use global"
    } else {
        "Preset default"
    };
    let display = theme.labels.map_or_else(
        || {
            format!(
                "{default_label} · {}",
                label_name(effective.label_placement())
            )
        },
        |labels| label_name(labels).to_owned(),
    );
    egui::ComboBox::from_id_salt("labels")
        .icon(ovenling_ui::chevron)
        .selected_text(display)
        .show_ui(ui, |ui| {
            ui.selectable_value(&mut theme.labels, None, default_label);
            for labels in [Labels::Center, Labels::Below, Labels::Side, Labels::None] {
                ui.selectable_value(&mut theme.labels, Some(labels), label_name(labels));
            }
        })
        .response
        .labelled_by(labels.id);
    ui.separator();
    ui.add_space(14.0);
    item_size(ui, theme, &effective, global.is_some());
}

fn item_size(ui: &mut egui::Ui, theme: &mut RawTheme, effective: &RawTheme, local: bool) {
    let mut diameter = effective
        .item_radius
        .unwrap_or_else(|| effective.default_item_radius())
        * 2.0;
    let minimum = effective
        .icon_size
        .map_or(32.0, |icon| (icon / 1.8 * 2.0).max(32.0));
    // Classic's implicit icon grows with its item, up to the 64 px icon limit.
    let maximum = if effective.preset() == Preset::Classic
        && effective.icon_size.is_none()
        && effective.label_placement() != Labels::Side
    {
        110.0
    } else {
        128.0
    };
    super::settings::field(ui, "Item size", "Size of each item on the menu.", |ui| {
        ui.spacing_mut().slider_width = (ui.available_width() - 90.0).max(100.0);
        let response = ui.add(
            egui::Slider::new(&mut diameter, minimum..=maximum)
                .suffix(" px")
                .clamping(egui::SliderClamping::Edits)
                .fixed_decimals(0),
        );
        response.widget_info(|| {
            egui::WidgetInfo::slider(ui.is_enabled(), f64::from(diameter), "Item size")
        });
        if response.changed() {
            theme.item_radius = Some(diameter / 2.0);
        }
    });
    if local
        && ui
            .add_enabled(
                theme.item_radius.is_some(),
                Icon::Reset.button("Use global item size"),
            )
            .clicked()
    {
        theme.item_radius = None;
    }
}

pub(super) fn advanced(ui: &mut egui::Ui, theme: &mut RawTheme, global: Option<&RawTheme>) {
    let effective = global.map_or_else(|| theme.clone(), |global| theme.with_fallback(global));
    let reset_to = if global.is_some() { "global" } else { "preset" };
    ui.spacing_mut().interact_size.y = ovenling_ui::CONTROL_HEIGHT;
    ui.spacing_mut().button_padding = egui::vec2(7.0, 3.0);
    ui.spacing_mut().item_spacing = egui::vec2(6.0, 6.0);
    colors(ui, theme, &effective, reset_to);
    ui.add_space(10.0);
    ovenling_ui::heading(ui, "Gradients");
    responsive_columns(ui, |ui, column, columns| {
        for (index, (name, value, inherited, item)) in [
            (
                "Background fill",
                &mut theme.gradients.background,
                global.map(|theme| &theme.gradients.background),
                false,
            ),
            (
                "Normal item fill",
                &mut theme.gradients.item,
                global.map(|theme| &theme.gradients.item),
                true,
            ),
            (
                "Selected item fill",
                &mut theme.gradients.selected_item,
                global.map(|theme| &theme.gradients.selected_item),
                true,
            ),
            (
                "Center fill",
                &mut theme.gradients.center,
                global.map(|theme| &theme.gradients.center),
                false,
            ),
        ]
        .into_iter()
        .enumerate()
        {
            if index % columns == column {
                super::navigation::mark(ui, name);
                gradient_card(ui, name, value, inherited, item);
                ui.add_space(6.0);
            }
        }
    });
    ui.add_space(10.0);
    sizing(ui, theme, &effective, reset_to);
    ui.add_space(10.0);
    ovenling_ui::heading(ui, "Effects");
    let classic = effective.preset() == Preset::Classic;
    responsive_columns(ui, |ui, column, columns| {
        if column == 0 {
            effect(
                ui,
                "Connections",
                &mut theme.connections,
                effective.connections.unwrap_or(classic),
                global.is_some(),
            );
        }
        if column == 1 || columns == 1 {
            effect(
                ui,
                "Shadows",
                &mut theme.shadows,
                effective.shadows.unwrap_or(classic),
                global.is_some(),
            );
        }
    });
    ui.add_space(10.0);
    let reset = if global.is_some() {
        "Use global advanced settings"
    } else {
        "Reset preset overrides"
    };
    if ui.add(Icon::Reset.button(reset)).clicked() {
        *theme = RawTheme {
            preset: theme.preset,
            labels: global.and(theme.labels),
            ..Default::default()
        };
    }
}

fn colors(ui: &mut egui::Ui, theme: &mut RawTheme, effective: &RawTheme, reset_to: &str) {
    let palette = effective.preset_colors();
    let defaults = effective.colors.with_fallback(&palette);
    ovenling_ui::heading(ui, "Colors");
    ui.label(
        egui::RichText::new(format!("Hex · opacity · reset to {reset_to}"))
            .size(12.0)
            .color(ovenling_ui::muted(ui)),
    );
    section(ui, "Surface and center", |ui| {
        responsive_columns(ui, |ui, column, columns| {
            for (index, (name, value, default)) in [
                (
                    "Background",
                    &mut theme.colors.background,
                    &defaults.background,
                ),
                ("Shadow", &mut theme.colors.shadow, &defaults.shadow),
                ("Center", &mut theme.colors.center, &defaults.center),
                (
                    "Center border",
                    &mut theme.colors.center_border,
                    &defaults.center_border,
                ),
                (
                    "Connections",
                    &mut theme.colors.connector,
                    &defaults.connector,
                ),
            ]
            .into_iter()
            .enumerate()
            {
                if index % columns == column {
                    super::navigation::mark(
                        ui,
                        if name == "Connections" {
                            "Connections color"
                        } else {
                            name
                        },
                    );
                    color(ui, name, value, default.as_deref().unwrap(), reset_to);
                }
            }
        });
    });
    ui.add_space(6.0);
    responsive_columns(ui, |ui, column, columns| {
        for (index, (title, fields)) in [
            (
                "Normal items",
                [
                    ("Fill", &mut theme.colors.item, &defaults.item),
                    ("Border", &mut theme.colors.border, &defaults.border),
                    ("Text", &mut theme.colors.text, &defaults.text),
                    ("Icon", &mut theme.colors.icon, &defaults.icon),
                ],
            ),
            (
                "Selected items",
                [
                    (
                        "Fill",
                        &mut theme.colors.selected_item,
                        &defaults.selected_item,
                    ),
                    (
                        "Border",
                        &mut theme.colors.selected_border,
                        &defaults.selected_border,
                    ),
                    (
                        "Text",
                        &mut theme.colors.selected_text,
                        &defaults.selected_text,
                    ),
                    (
                        "Icon",
                        &mut theme.colors.selected_icon,
                        &defaults.selected_icon,
                    ),
                ],
            ),
        ]
        .into_iter()
        .enumerate()
        {
            if index % columns == column {
                section(ui, title, |ui| {
                    for (name, value, default) in fields {
                        super::navigation::mark(ui, &color_key(index, name));
                        color(ui, name, value, default.as_deref().unwrap(), reset_to);
                    }
                });
            }
        }
    });
}

fn color_key(index: usize, name: &str) -> String {
    let prefix = if index == 0 { "Normal" } else { "Selected" };
    let suffix = if index == 1 && name == "Border" {
        " color"
    } else {
        ""
    };
    format!("{prefix} {}{suffix}", name.to_lowercase())
}

fn sizing(ui: &mut egui::Ui, theme: &mut RawTheme, effective: &RawTheme, reset_to: &str) {
    ovenling_ui::heading(ui, "Size and spacing");
    let classic = effective.preset() == Preset::Classic;
    responsive_columns(ui, |ui, column, columns| {
        for (index, (name, value, default, min, max)) in [
            (
                "Item radius",
                &mut theme.item_radius,
                effective
                    .item_radius
                    .unwrap_or_else(|| effective.default_item_radius()),
                16.0,
                64.0,
            ),
            (
                "Center radius",
                &mut theme.center_radius,
                effective
                    .center_radius
                    .unwrap_or(if classic { 44.0 } else { 18.0 }),
                8.0,
                56.0,
            ),
            (
                "Icon size",
                &mut theme.icon_size,
                effective
                    .icon_size
                    .unwrap_or_else(|| effective.default_icon_size()),
                8.0,
                64.0,
            ),
            (
                "Text size",
                &mut theme.label_size,
                effective.label_size.unwrap_or(13.0),
                8.0,
                24.0,
            ),
            (
                "Label width",
                &mut theme.label_width,
                effective.label_width.unwrap_or(96.0),
                32.0,
                240.0,
            ),
            (
                "Label gap",
                &mut theme.label_gap,
                effective.label_gap.unwrap_or(8.0),
                0.0,
                32.0,
            ),
            (
                "Border width",
                &mut theme.border_width,
                effective.border_width.unwrap_or(1.0),
                0.0,
                6.0,
            ),
            (
                "Selected border",
                &mut theme.selected_border_width,
                effective.selected_border_width.unwrap_or(2.5),
                0.0,
                8.0,
            ),
        ]
        .into_iter()
        .enumerate()
        {
            if index % columns == column {
                dimension(ui, name, value, default, min, max, reset_to);
            }
        }
    });
}

fn responsive_columns(ui: &mut egui::Ui, mut contents: impl FnMut(&mut egui::Ui, usize, usize)) {
    if ui.available_width() >= 842.0 {
        ui.columns(2, |uis| {
            for (column, ui) in uis.iter_mut().enumerate() {
                contents(ui, column, 2);
            }
        });
    } else {
        contents(ui, 0, 1);
    }
}

fn section(ui: &mut egui::Ui, title: &str, contents: impl FnOnce(&mut egui::Ui)) {
    ui.push_id(title, |ui| {
        egui::Frame::new()
            .fill(ui.visuals().faint_bg_color)
            .stroke(egui::Stroke::new(
                1.0,
                ui.visuals().widgets.noninteractive.bg_stroke.color,
            ))
            .corner_radius(7)
            .inner_margin(10)
            .show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.strong(title);
                contents(ui);
            });
    });
}

fn label(ui: &mut egui::Ui, name: &str, width: f32) {
    ui.allocate_ui_with_layout(
        egui::vec2(width, ovenling_ui::CONTROL_HEIGHT),
        egui::Layout::left_to_right(egui::Align::Center),
        |ui| {
            ui.set_width(width);
            ui.add(egui::Label::new(name).truncate())
                .on_hover_text(name);
        },
    );
}

fn rgba(hex: &str) -> Option<[u8; 4]> {
    let value = hex.strip_prefix('#')?;
    if !matches!(value.len(), 6 | 8) {
        return None;
    }
    let bytes = u32::from_str_radix(value, 16).ok()?.to_be_bytes();
    Some(if value.len() == 6 {
        [bytes[1], bytes[2], bytes[3], 255]
    } else {
        bytes
    })
}

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Opacity is bounded to 0..100%.
fn color(ui: &mut egui::Ui, name: &str, value: &mut Option<String>, default: &str, reset_to: &str) {
    ui.push_id(name, |ui| {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = ovenling_ui::RESET_GAP;
            let width = ui.available_width();
            label(
                ui,
                name,
                ovenling_ui::label_width(width).min((width - 288.).max(74.)),
            );
            let mut hex = value.as_deref().unwrap_or(default).to_owned();
            let channels = rgba(&hex);
            if let Some(mut channels) = channels {
                if ovenling_ui::color(ui, &mut channels).changed() {
                    hex = format!(
                        "#{:02x}{:02x}{:02x}{:02x}",
                        channels[0], channels[1], channels[2], channels[3]
                    );
                    *value = Some(hex.clone());
                }
            } else {
                ui.label("?")
                    .on_hover_text("Invalid color; use #RRGGBB or #RRGGBBAA");
            }
            if ui
                .add(
                    ovenling_ui::text(&mut hex, "#RRGGBB")
                        .desired_width(82.0)
                        .font(egui::TextStyle::Monospace),
                )
                .changed()
            {
                *value = Some(hex.clone());
            }
            let channels = rgba(&hex);
            let mut opacity = channels.map_or(100.0, |c| f32::from(c[3]) * 100.0 / 255.0);
            let response = ui
                .add_enabled_ui(channels.is_some(), |ui| {
                    ovenling_ui::number(ui, 86., "Opacity", &mut opacity, 0.0..=100.0, 1., "%")
                        .response()
                })
                .inner;
            if response.changed()
                && let Some(mut channels) = channels
            {
                channels[3] = (opacity * 255.0 / 100.0).round() as u8;
                *value = Some(format!(
                    "#{:02x}{:02x}{:02x}{:02x}",
                    channels[0], channels[1], channels[2], channels[3]
                ));
            }
            response.on_hover_text("Opacity");
            if ovenling_ui::reset_button(
                ui,
                value.is_some(),
                Icon::Reset
                    .control(format!("Reset {name} to {reset_to} ({default})"))
                    .frame(false),
            )
            .clicked()
            {
                *value = None;
            }
        });
    });
}

fn dimension(
    ui: &mut egui::Ui,
    name: &str,
    value: &mut Option<f32>,
    default: f32,
    min: f32,
    max: f32,
    reset_to: &str,
) {
    super::navigation::mark(ui, name);
    ui.push_id(name, |ui| {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = ovenling_ui::RESET_GAP;
            label(ui, name, ovenling_ui::label_width(ui.available_width()));
            let mut current = value.unwrap_or(default);
            if ovenling_ui::number(ui, 106., name, &mut current, min..=max, 0.5, " px")
                .field
                .changed()
            {
                *value = Some(current);
            }
            if ovenling_ui::reset_button(
                ui,
                value.is_some(),
                Icon::Reset
                    .control(format!("Reset {name} to {reset_to} ({default})"))
                    .frame(false),
            )
            .clicked()
            {
                *value = None;
            }
        });
    });
}

fn effect(ui: &mut egui::Ui, name: &str, value: &mut Option<bool>, default: bool, local: bool) {
    super::navigation::mark(ui, name);
    ui.push_id(name, |ui| {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = ovenling_ui::RESET_GAP;
            label(ui, name, ovenling_ui::label_width(ui.available_width()));
            egui::ComboBox::from_id_salt("effect")
                .width(106.)
                .icon(ovenling_ui::chevron)
                .selected_text(match (value.as_ref(), local, default) {
                    (None, true, true) => "Global · on",
                    (None, true, false) => "Global · off",
                    (None, false, true) => "Preset · on",
                    (None, false, false) => "Preset · off",
                    (Some(true), _, _) => "On",
                    (Some(false), _, _) => "Off",
                })
                .show_ui(ui, |ui| {
                    ui.selectable_value(
                        value,
                        None,
                        if local {
                            "Use global"
                        } else {
                            "Preset default"
                        },
                    );
                    ui.selectable_value(value, Some(true), "On");
                    ui.selectable_value(value, Some(false), "Off");
                });
            if ovenling_ui::reset(
                ui,
                value.is_some(),
                if local {
                    "global effect"
                } else {
                    "preset effect"
                },
            )
            .clicked()
            {
                *value = None;
            }
        });
    });
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Fill {
    Inherit,
    Solid,
    Linear,
    Radial,
}

impl Fill {
    fn of(gradient: Option<&RawGradient>) -> Self {
        match gradient {
            None | Some(RawGradient::Solid {}) => Self::Solid,
            Some(RawGradient::Linear { .. }) => Self::Linear,
            Some(RawGradient::Radial { .. }) => Self::Radial,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Inherit => "Use global",
            Self::Solid => "Solid",
            Self::Linear => "Linear gradient",
            Self::Radial => "Radial gradient",
        }
    }
}

fn gradient_card(
    ui: &mut egui::Ui,
    name: &str,
    value: &mut Option<RawGradient>,
    inherited: Option<&Option<RawGradient>>,
    item: bool,
) {
    section(ui, name, |ui| {
        let before = if value.is_none() && inherited.is_some() {
            Fill::Inherit
        } else {
            Fill::of(value.as_ref())
        };
        let mut fill = before;
        let inherited_gradient = inherited.and_then(Option::as_ref);
        let display = if before == Fill::Inherit {
            format!("Global · {}", Fill::of(inherited_gradient).label())
        } else {
            before.label().to_owned()
        };
        egui::ComboBox::from_id_salt("fill-kind")
            .icon(ovenling_ui::chevron)
            .selected_text(display)
            .show_ui(ui, |ui| {
                if inherited.is_some() {
                    ui.selectable_value(&mut fill, Fill::Inherit, Fill::Inherit.label());
                }
                for choice in [Fill::Solid, Fill::Linear, Fill::Radial] {
                    ui.selectable_value(&mut fill, choice, choice.label());
                }
            });
        let effective = value.as_ref().or(inherited_gradient);
        let (from, to, space, origin, angle) = match effective {
            Some(RawGradient::Linear {
                from,
                to,
                space,
                origin,
                angle,
            }) => (from.clone(), to.clone(), *space, *origin, *angle),
            Some(RawGradient::Radial {
                from,
                to,
                space,
                origin,
            }) => (from.clone(), to.clone(), *space, *origin, 0.0),
            None | Some(RawGradient::Solid {}) => (
                "#416fb1ff".into(),
                "#a46bc080".into(),
                if item {
                    GradientSpace::Item
                } else {
                    GradientSpace::Screen
                },
                None,
                if item { 0.0 } else { 90.0 },
            ),
        };
        let mut draft = if fill == Fill::Radial
            || (fill == Fill::Inherit && Fill::of(inherited_gradient) == Fill::Radial)
        {
            RawGradient::Radial {
                from,
                to,
                space,
                origin,
            }
        } else {
            RawGradient::Linear {
                from,
                to,
                angle,
                space,
                origin,
            }
        };
        let editable = matches!(fill, Fill::Linear | Fill::Radial);
        gradient_controls(ui, &mut draft, item, editable);
        if editable {
            *value = Some(draft);
        } else if before != fill {
            *value = (fill == Fill::Solid && inherited.is_some()).then_some(RawGradient::Solid {});
        }
    });
}

fn gradient_controls(ui: &mut egui::Ui, draft: &mut RawGradient, item: bool, enabled: bool) {
    ui.add_enabled_ui(enabled, |ui| {
        let (from, to, space, origin) = match draft {
            RawGradient::Linear {
                from,
                to,
                space,
                origin,
                ..
            }
            | RawGradient::Radial {
                from,
                to,
                space,
                origin,
            } => (from, to, space, origin),
            RawGradient::Solid {} => return,
        };
        let mut first = Some(from.clone());
        let mut last = Some(to.clone());
        color(ui, "Start", &mut first, "#416fb1ff", "default");
        color(ui, "End", &mut last, "#a46bc080", "default");
        *from = first.unwrap_or_else(|| "#416fb1ff".into());
        *to = last.unwrap_or_else(|| "#a46bc080".into());
        ui.horizontal_wrapped(|ui| {
            if item {
                let mut rotate = *space == GradientSpace::Item;
                if super::settings_switch(ui, &mut rotate, "Rotate with item").changed() {
                    *space = if rotate {
                        GradientSpace::Item
                    } else {
                        GradientSpace::Screen
                    };
                }
            }
            let mut automatic = origin.is_none();
            if super::settings_switch(ui, &mut automatic, "Automatic origin").changed() {
                *origin = (!automatic).then(GradientOrigin::default);
            }
        });
        let mut point = origin.unwrap_or_default();
        ui.add_enabled_ui(origin.is_some(), |ui| {
            ui.horizontal(|ui| {
                ui.label("Inline");
                ui.add(
                    egui::DragValue::new(&mut point.inline)
                        .range(0.0..=1.0)
                        .clamp_existing_to_range(false)
                        .speed(0.01),
                );
                ui.label("Block");
                ui.add(
                    egui::DragValue::new(&mut point.block)
                        .range(0.0..=1.0)
                        .clamp_existing_to_range(false)
                        .speed(0.01),
                );
            });
        });
        if origin.is_some() {
            *origin = Some(point);
        }
        if let RawGradient::Linear { angle, .. } = draft {
            ui.horizontal(|ui| {
                ui.label("Direction");
                ui.add(
                    egui::DragValue::new(angle)
                        .range(0.0..=360.0)
                        .clamp_existing_to_range(false)
                        .suffix("°")
                        .speed(1.0),
                );
            });
        } else {
            ui.add_enabled(false, egui::Label::new("Radial fill · no direction"));
        }
    });
}

fn label_name(labels: Labels) -> &'static str {
    match labels {
        Labels::Center => "Center",
        Labels::Below => "Below",
        Labels::Side => "Side",
        Labels::None => "No labels",
    }
}
fn preset_card(
    ui: &mut egui::Ui,
    preset: Preset,
    label: &str,
    selected: bool,
    size: f32,
) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(egui::vec2(size, size), egui::Sense::click());
    let p = ui.painter();
    let stroke = egui::Stroke::new(
        1.0,
        if selected {
            ovenling_ui::surface(ui, ovenling_ui::ACCENT)
        } else {
            ui.visuals().widgets.inactive.bg_stroke.color
        },
    );
    p.rect(
        rect.shrink(2.0),
        ovenling_ui::CONTROL_RADIUS,
        if selected {
            ovenling_ui::selected_fill(ui.visuals().dark_mode)
        } else {
            ui.visuals().panel_fill
        },
        stroke,
        egui::StrokeKind::Inside,
    );
    let preview_rect = egui::Rect::from_min_max(
        rect.left_top() + egui::vec2(12.0, 12.0),
        rect.right_bottom() - egui::vec2(12.0, 28.0),
    );
    // Give the original artwork room, shrinking only when the slot cannot contain it.
    let scale = (preview_rect.width().min(preview_rect.height()) / 60.0).clamp(0.0, 1.0);
    let center = preview_rect.center();
    let p = ui
        .painter()
        .with_clip_rect(ui.clip_rect().intersect(preview_rect));
    let fill = ovenling_ui::surface(ui, ovenling_ui::ACCENT);
    for i in 0_u16..4 {
        let angle = f32::from(i) * std::f32::consts::FRAC_PI_2;
        let dir = egui::vec2(angle.cos(), angle.sin());
        if matches!(preset, Preset::Pie | Preset::Donut) {
            let inner = if preset == Preset::Donut { 17.0 } else { 7.0 } * scale;
            let outer = 25.0 * scale;
            let mut mesh = egui::Mesh::default();
            for j in 0_u16..=12 {
                let a = angle - 0.65 + f32::from(j) * 1.3 / 12.0;
                let dir = egui::vec2(a.cos(), a.sin());
                mesh.colored_vertex(center + dir * inner, fill);
                mesh.colored_vertex(center + dir * outer, fill);
                if j > 0 {
                    let b = u32::from(j - 1) * 2;
                    mesh.add_triangle(b, b + 1, b + 2);
                    mesh.add_triangle(b + 1, b + 3, b + 2);
                }
            }
            p.add(egui::Shape::mesh(mesh));
        } else {
            let at = center + dir * 20.0 * scale;
            if preset == Preset::Classic {
                p.line_segment([center, at], stroke);
            }
            if preset == Preset::Hex {
                p.add(egui::Shape::convex_polygon(
                    (0_u16..6)
                        .map(|n| {
                            let a = f32::from(n) * std::f32::consts::TAU / 6.0;
                            at + egui::vec2(a.cos(), a.sin()) * 8.0 * scale
                        })
                        .collect(),
                    fill,
                    stroke,
                ));
            } else {
                p.circle_filled(
                    at,
                    if preset == Preset::Clean { 3.0 } else { 8.0 } * scale,
                    fill,
                );
            }
        }
    }
    p.circle_filled(
        center,
        4.0 * scale,
        ovenling_ui::surface(ui, ovenling_ui::ACCENT),
    );
    ui.painter().text(
        rect.center_bottom() - egui::vec2(0.0, 16.0),
        egui::Align2::CENTER_CENTER,
        label,
        egui::FontId::proportional(ovenling_ui::BODY_SIZE),
        ui.visuals().text_color(),
    );
    ovenling_ui::focus_ring(ui, &response);
    response.widget_info(|| {
        egui::WidgetInfo::selected(
            egui::WidgetType::SelectableLabel,
            ui.is_enabled(),
            selected,
            label,
        )
    });
    response
}
