//! Lua spelling of the typed theme schema.

use super::{ScriptError, optional_string, reject_unknown, schema_error};
use crate::theme::{GradientOrigin, RawColors, RawGradient, RawGradients, RawTheme};
use mlua::Table;

pub(super) fn decode(table: &Table) -> Result<RawTheme, ScriptError> {
    reject_unknown(
        table,
        &[
            "preset",
            "labels",
            "colors",
            "gradients",
            "item_radius",
            "center_radius",
            "icon_size",
            "label_size",
            "label_width",
            "label_gap",
            "border_width",
            "selected_border_width",
            "connections",
            "shadows",
        ],
    )?;
    let colors = table
        .get::<Option<Table>>("colors")
        .map_err(schema_error)?
        .as_ref()
        .map(decode_colors)
        .transpose()?
        .unwrap_or_default();
    Ok(RawTheme {
        preset: enumeration(table, "preset")?,
        labels: enumeration(table, "labels")?,
        colors,
        gradients: table
            .get::<Option<Table>>("gradients")
            .map_err(schema_error)?
            .as_ref()
            .map(decode_gradients)
            .transpose()?
            .unwrap_or_default(),
        item_radius: table.get("item_radius").map_err(schema_error)?,
        center_radius: table.get("center_radius").map_err(schema_error)?,
        icon_size: table.get("icon_size").map_err(schema_error)?,
        label_size: table.get("label_size").map_err(schema_error)?,
        label_width: table.get("label_width").map_err(schema_error)?,
        label_gap: table.get("label_gap").map_err(schema_error)?,
        border_width: table.get("border_width").map_err(schema_error)?,
        selected_border_width: table.get("selected_border_width").map_err(schema_error)?,
        connections: table.get("connections").map_err(schema_error)?,
        shadows: table.get("shadows").map_err(schema_error)?,
    })
}

fn decode_gradients(table: &Table) -> Result<RawGradients, ScriptError> {
    reject_unknown(table, &["background", "item", "selected_item", "center"])?;
    let decode = |name| -> Result<Option<RawGradient>, ScriptError> {
        let Some(value) = table.get::<Option<Table>>(name).map_err(schema_error)? else {
            return Ok(None);
        };
        let kind: String = value.get("type").map_err(schema_error)?;
        let from = value.get("from").map_err(schema_error)?;
        let to = value.get("to").map_err(schema_error)?;
        let space = enumeration(&value, "space")?.unwrap_or_default();
        let origin = value
            .get::<Option<Table>>("origin")
            .map_err(schema_error)?
            .map(|point| -> Result<GradientOrigin, ScriptError> {
                reject_unknown(&point, &["inline", "block"])?;
                Ok(GradientOrigin {
                    inline: point
                        .get::<Option<f32>>("inline")
                        .map_err(schema_error)?
                        .unwrap_or(0.5),
                    block: point
                        .get::<Option<f32>>("block")
                        .map_err(schema_error)?
                        .unwrap_or(0.5),
                })
            })
            .transpose()?;
        match kind.as_str() {
            "linear" => {
                reject_unknown(&value, &["type", "from", "to", "angle", "space", "origin"])?;
                Ok(Some(RawGradient::Linear {
                    from,
                    to,
                    space,
                    origin,
                    angle: value
                        .get::<Option<f32>>("angle")
                        .map_err(schema_error)?
                        .unwrap_or(0.0),
                }))
            }
            "radial" => {
                reject_unknown(&value, &["type", "from", "to", "space", "origin"])?;
                Ok(Some(RawGradient::Radial {
                    from,
                    to,
                    space,
                    origin,
                }))
            }
            _ => Err(ScriptError::Invalid {
                reason: "invalid_gradient_type",
            }),
        }
    };
    Ok(RawGradients {
        background: decode("background")?,
        item: decode("item")?,
        selected_item: decode("selected_item")?,
        center: decode("center")?,
    })
}

fn enumeration<T: serde::de::DeserializeOwned>(
    table: &Table,
    key: &str,
) -> Result<Option<T>, ScriptError> {
    optional_string(table, key)?
        .map(|value| {
            serde_json::from_value(serde_json::Value::String(value)).map_err(|_| {
                ScriptError::Invalid {
                    reason: "invalid_theme_option",
                }
            })
        })
        .transpose()
}

fn decode_colors(table: &Table) -> Result<RawColors, ScriptError> {
    reject_unknown(
        table,
        &[
            "background",
            "item",
            "border",
            "selected_item",
            "selected_border",
            "text",
            "selected_text",
            "icon",
            "selected_icon",
            "center",
            "center_border",
            "connector",
            "shadow",
        ],
    )?;
    Ok(RawColors {
        background: optional_string(table, "background")?,
        item: optional_string(table, "item")?,
        border: optional_string(table, "border")?,
        selected_item: optional_string(table, "selected_item")?,
        selected_border: optional_string(table, "selected_border")?,
        text: optional_string(table, "text")?,
        selected_text: optional_string(table, "selected_text")?,
        icon: optional_string(table, "icon")?,
        selected_icon: optional_string(table, "selected_icon")?,
        center: optional_string(table, "center")?,
        center_border: optional_string(table, "center_border")?,
        connector: optional_string(table, "connector")?,
        shadow: optional_string(table, "shadow")?,
    })
}
