# Themes

Swirl has six built-in appearances, with independently configurable labels,
palette, and visual sizes.

| `preset` | Appearance | Default labels |
| --- | --- | --- |
| `classic` | Connected circular items and a center caption; the existing default | `center` |
| `round` | Separate circular items and a quiet center dot | `below` |
| `hex` | Separate regular hexagons, including the center and back buttons | `below` |
| `donut` | Separated annular sectors around an empty center hole | `below` |
| `pie` | Equal sectors filling the wheel around its neutral center, with narrow gaps | `below` |
| `clean` | Unframed icons, a center dot, and a selection underline | `below` |

All presets retain the existing 50% grab threshold, 100% click
threshold, 125% automatic hover threshold, keyboard shortcuts, and menu modes.
Dragged items and their labels follow the pointer; back buttons and returning
parents keep their existing animations. Donut segments use the same angular
layout as selection, including explicitly positioned items and the parent gap.
Pie uses equal angular cells for both drawing and selection, fitting custom
angles as closely as possible instead of treating them as exact positions.


Named system icons and desktop-entry artwork automatically use the desktop's icon theme. Swirl reads GTK/KDE/Qt preferences or the desktop settings provider while preparing icons; missing or invalid preferences fall back to `hicolor`. Each icon generation captures its theme, so rendering performs no preference reads. Reloading configuration or reopening the editor picks up a changed desktop preference. There is no icon-theme setting in TOML, Home Manager or the editor. Old `iconTheme`/`icon_theme` fields are rejected.

## Configuration

Set global appearance in `config.toml` under `[theme]`. An individual menu
file can use the same section to override any setting, including one palette
color or one fill. Omitted values follow the global theme. When both scopes
omit a value, the menu's effective preset sets its default.

```toml
# menus/work.toml
[theme]
preset = "pie"

[theme.colors]
selectedItem = "#355b91"

[theme.gradients.item]
type = "solid"
```

The solid fill setting uses the palette color if the global theme defines a
gradient for that surface. A writable overlay may use the value `"inherit"`
on a field, color, or gradient to clear the corresponding setting from the
managed file. A gradient table in a writable overlay can set `replace = true`
to replace the whole managed fill.

In Home Manager:

```nix
services.swirl.settings.theme = {
  preset = "hex";
  labels = "side";
  colors = {
    selectedItem = "#355b91";
    selectedBorder = "#a8d2ff";
  };
};
```

Use the same `theme` fields in an entry of `services.swirl.settings.menus`
for individual menu overrides.

Omitted options use the preset defaults. Nix nullable options use `null` for
the same behavior. Invalid names, colors, unknown fields, nonfinite numbers,
or out-of-range sizes reject the entire replacement configuration. A valid
reload applies to the next invocation; an already open menu keeps its captured
theme. Temporary `swirl --dmenu`
menus inherit the current configured theme.

Use `swirld --check` to validate the current TOML library.

### Pie: equal sectors

Set `preset = "pie"` under `[theme]` in TOML or
`services.swirl.settings.theme.preset = "pie";` in Home Manager. The editor offers
**Pie** under Appearance.

Each sector is capped at 180° (50% of the circle): one item uses a semicircle,
two use 180° each, three use 120° each, and so on. Narrow gaps separate neighboring
sectors. For one item, the opposite half stays empty and does not select the item.
The neutral center remains open, and submenus reserve one equal cell for the
back direction.
For example, two children plus the back direction each receive a 120° cell.

Custom item angles act as preferences. Swirl keeps their clockwise order and
rotates the equal layout to minimize the fixed items' squared angular deviation.
Automatic items occupy the remaining slots. In submenus the parent direction
stays fixed, and Swirl chooses the closest cyclic assignment of children to the
remaining slots. Compatible requests remain exact; conflicting requests share
the adjustment. The original angles remain saved and regain their exact meaning
when switching to another preset.

Pointer selection, keyboard folder placement, gamepad directions, and the editor
use the same fitted positions. Pie supports the existing colors, transparency,
item-relative gradients, label options, and drag/return animations.

## Label placement

- `center`: the selected item's name is wrapped in the center; the menu name is
  shown while nothing is selected. Nested menus also show their breadcrumb.
- `below`: each name is centered horizontally beneath its complete item shape.
  Pie and Donut instead place names directly beneath the icons inside their
  slices. Donut captions stay horizontally centered on their icons.
- `side`: left-side names precede the icon and right-side names follow it, on
  the same horizontal line. Exactly vertical items use the right side. Icons
  default to the visible text height. Pie places these labels beside its icons;
  other framed presets place them beside the complete shape.
- `none`: no item, menu, or breadcrumb names are drawn. Icons, branch markers,
  back arrows, and selection feedback remain visible.

Text uses the existing bundled Inter font. External names are ellipsized at
`labelWidth`; center names wrap to three lines and shrink down to 8 logical
pixels. Pie captions slide beneath or beside their icons and shrink as needed to remain
inside their slice. Donut below captions shrink in place to fit inside their slice; they do not move
sideways away from their icons. The Donut band grows symmetrically when needed
to accommodate inside captions, preserving each icon's radial midpoint.

External captions are hidden when their placement would cover another item or
caption. Below captions need a clear gap to their own item. Side captions can
move farther outward on the same horizontal line. The selected caption gets
first choice of placement. Captions fade as they become hidden or visible.
Item and parent-trail connections leave a gap wherever they cross a visible
label.

Icons in Pie and Donut sit at the angular and radial midpoint of the visible
slice. Each folder shows one miniature item shape per direct child, above its
icon; grandchildren do not contribute to that count. The back button retains
its arrow. Compare [Pie](editor-previews/content-pie.png) and
[Donut](editor-previews/content-donut.png) with seven items.

## Palette

Colors accept `#RRGGBB` or `#RRGGBBAA`; the last pair is opacity. Every color is
optional. `background` defaults to transparent, so the desktop remains visible.
Set it to, for example, `#121620c0` for a navy backdrop. That backdrop covers the
overlay's outputs and still permits the overlay's normal input capture.

| TOML and Nix key | Purpose |
| --- | --- |
| `background` | Full overlay backdrop |
| `item` | Idle item and back-button fill |
| `border` | Idle item outline and idle spokes |
| `selectedItem` | Selected item fill |
| `selectedBorder` | Selected outline, spoke, or clean underline |
| `text` | Idle labels, back arrows, and center dot |
| `selectedText` | Selected label |
| `icon` | Monochrome icons and branch markers |
| `selectedIcon` | Selected monochrome icon |
| `center` | Center shape and center-caption background |
| `centerBorder` | Center and back-button outlines |
| `connector` | Lines through the parent trail |
| `shadow` | Item shadows |

Monochrome icons are tinted at draw time, so selection can change their color.
Colored application logos, emoji, and multitone images retain their artwork.
The opacity of `icon` and `selectedIcon` also applies to colored artwork.
Clean omits item fills and outlines; its selected icon and underline carry the
selection state. `connections` and `shadows` are optional booleans, enabled by
default only in Classic.

## Gradients and opacity

All palette colors and gradient stops accept an alpha byte: `00` is transparent,
`80` is about 50% opaque, and `ff` is fully opaque. Six-digit colors are opaque.
The editor exposes opacity sliders for every enabled color and gradient stop.

Use `theme.gradients` to replace the corresponding solid fill:

```toml
[theme]
preset = "round"

[theme.gradients]
item = { type = "linear", from = "#416fb1cc", to = "#a46bc060", angle = 90 }
selectedItem = { type = "radial", from = "#b9d8ffff", to = "#416fb180" }
background = { type = "radial", from = "#12162080", to = "#12162000" }
```

The supported keys are `background`, `item` (including back buttons),
`selectedItem`, and `center` (including center-caption backgrounds).
Linear gradients run from `from` to `to`; `angle` is clockwise from the inline
axis. Angles range from 0° to 360° and default to 0°. Radial gradients have no
angle; their origin can move within the shape.
Background gradients fill each output; item gradients follow their moving shape.
An omitted gradient uses its palette color. Clean continues to omit item fills.

The equivalent Home Manager options use camelCase for `selectedItem`:

```nix
services.swirl.settings.theme.gradients = {
  item = { type = "linear"; from = "#416fb1cc"; to = "#a46bc060"; angle = 90; };
  selectedItem = { type = "radial"; from = "#b9d8ffff"; to = "#416fb180"; };
};
```

Nix accepts `null` to disable a gradient. Borders, text, icons, connections, and
shadows use their solid palette colors, including their configured opacity.

### Item coordinates and starting positions

Set `space = "item"` to rotate a gradient's origin and direction with each item's
current position around the menu, including during dragging and animation.
This also applies to back buttons. The two axes follow the radial menu:

| Axis | Positive direction | Position 0 | Position 1 |
| --- | --- | --- | --- |
| `inline` | Outward from the menu center | Inner edge | Outer edge |
| `block` | Clockwise around the menu | Counterclockwise edge | Clockwise edge |

`origin = { inline = 0.5, block = 0.5 }` places the start at the item's center.
Each coordinate accepts 0–1; an omitted coordinate defaults to 0.5. The origin
is measured within the bounds along these axes. On nonrectangular shapes, the
corners of that coordinate area can fall outside the visible shape.

For linear fills, 0° follows inline/outward, 90° follows block/clockwise, 180°
points inward, and 270° points counterclockwise. Other angles mix the two axes.
The first color holds before the origin; the transition ends at the farthest
edge of the bounds in the chosen direction. An origin on that ending edge
produces a zero-length transition. A radial origin moves the center of its
color field; its existing half-width/half-height radii remain unchanged.

```toml
[theme.gradients.item]
type = "linear"
space = "item"
origin = { inline = 0.2, block = 0.5 }
angle = 0
from = "#416fb1cc"
to = "#a46bc060"

[theme.gradients.selectedItem]
type = "radial"
space = "item"
origin = { inline = 0.3, block = 0.25 }
from = "#b9d8ffff"
to = "#416fb180"
```

Home Manager uses the same names:

```nix
services.swirl.settings.theme.gradients.item = {
  type = "linear"; space = "item"; angle = 90;
  origin = { inline = 0.2; block = 0.5; };
  from = "#416fb1cc"; to = "#a46bc060";
};
```

The default `space = "screen"` preserves existing configurations: inline points
right and block points down. Background and center fills have no item rotation
and use those axes in either space. An omitted origin (or Nix `null`) starts a
linear gradient at the edge and a radial gradient at the center.

In the editor, **Rotate with item** chooses the coordinate space. Turn off
**Automatic start/origin** to edit the Inline and Block sliders. The direction
menu offers both axes and their reverses, with a numeric angle for other
directions. New item gradients enable rotation; existing ones retain their
saved coordinate space.

## Visual sizes

All values are logical pixels, scaled for each output. Input radii and item
angles do not change. Circular and hexagonal items shrink when necessary to
fit close neighbors. Back buttons use the configured item radius.

| TOML and Nix key | Allowed range | Default |
| --- | --- | --- |
| `itemRadius` | 16–64 | 32; Hex 40; side-label Round 20 / Hex 26 |
| `centerRadius` | 8–56 | Classic 44; others 18; Clean draws only a dot |
| `iconSize` | 8–64 | Classic 1.15 × item radius; others 28; side labels use text size |
| `labelSize` | 8–24 | 13 |
| `labelWidth` | 32–240 | 96 |
| `labelGap` | 0–32 | 8 |
| `borderWidth` | 0–6 | 1 |
| `selectedBorderWidth` | 0–8 | 2.5 |

For framed presets, icon size must not exceed 1.8 × item radius. Sizing changes
are visual: gestures still use the shared ring radius rather than the shape's
outline. Themes do not introduce a separate polling loop or renderer.

### Text rendering at display size

The shared renderer keeps the original cosmic-text/Swash text and font settings
with each label. It rasterizes again at the caption's displayed pixel height,
including canvas zoom and slice fitting. Linear texture filtering keeps moving
text smooth; an 80 ms settling window avoids rebuilding glyphs on every zoom
step. Each label retains only its latest replacement texture. Hidden labels
do not keep the overlay requesting animation frames.

See [the updated text screenshot](editor-previews/text-display-size.png).
