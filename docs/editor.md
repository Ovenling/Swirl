# Visual menu editor

On Windows, select **Swirl Settings** in the Start menu. On Linux, start
**Swirl Menu Editor** from your launcher or run `swirl-editor`.

The editor reads the `config.nix.toml`/`config.toml` pair and matching `menus/<name>.nix.toml`/`menus/<name>.toml` pairs under `%APPDATA%\ing.ovenl.swirl` on Windows or `$XDG_CONFIG_HOME/ing.ovenl.swirl/` (normally `~/.config/ing.ovenl.swirl/`) on Linux. A `.nix.toml` file is the read-only managed base; keys present in the ordinary `.toml` file override it. Global settings use the `config` pair, desktop bindings use the `shortcuts` pair, and each pair in `menus/` contains one logical menu. If the directory is empty, a starter menu is offered and saved there with **Save**.

There are no Open, Save As, or Lua source controls. Lua configuration loading is temporarily disabled; old scripts remain untouched and are not executed or imported.

The editor works without a running Swirl daemon. The same egui interface
uses OpenGL on X11 and Wayland. Windows uses Direct3D 12 when available and falls back to software rendering. On Windows the
initial window fits the monitor's work area and respects display scaling.

## Editing menus

![The menu library and its context menu](editor-previews/toml-menu-library.png)

- Add, name, reorder, or remove menus in the left panel. The default menu is
  marked, and conditional menus are evaluated in their displayed order.
- Add actions or nested folders. Drag an item onto a folder or another menu to
  move it. Right-click an item for Move up, Move down, Move to folder,
  Duplicate, and Delete. Duplicate creates fresh IDs throughout the copied tree.
- Click an item in the radial preview to inspect it. Double-click a folder to
  enter it. Click the back circle, use the breadcrumb, right-click, or press
  Backspace outside a text field to return.
- Drag a preview item to choose its exact angle. Hold Shift to snap to 15°.
  **Automatic** returns it to automatic placement. The preview fits
  the ring, including dense menus.
- Scroll over the canvas to zoom around the pointer. Drag empty canvas space
  to pan; middle-drag or hold Space while dragging to pan from anywhere.
  **Fit** restores the fitted view. Camera movement does not modify the file.
- Set an item's name, icon, and menu shortcut. Use system icons from the
  installed Linux theme or Windows applications and Start menu shortcuts.
  Other sources include `lucide:<name>`, `emoji:` sequences, absolute
  image paths, embedded data URIs, and HTTP(S) URLs. Supported image formats
  are PNG, SVG, JPEG (`.jpg` or `.jpeg`), WebP (`.webp`), and JPEG XL (`.jxl`).
  For animated WebP and JPEG XL, Swirl uses the first display frame as a still
  icon. For embedded JPEG, WebP, and JPEG XL images, use
  `data:image/jpeg;base64,...`, `data:image/webp;base64,...`, and
  `data:image/jxl;base64,...`, respectively. The preview uses the same renderer
  and icon resolver as the overlay. **Browse Lucide icons…** and **Browse system
  icons…** open a searchable gallery. Select a tile to assign it to the item.
- Choose Command (one program or argument per row), Application,
  File or URL, Keyboard shortcut, Paste text, or Keyboard macro. Macro steps
  can press/release keys, wait, invoke shortcuts, and paste text.
- Select a menu to set conditions based on application, window title, and screen
  area. Open **Settings** to change its opening behavior, position, and
  appearance or to edit the global defaults.
- **Pie** in Appearance fills equal sectors with narrow gaps, capped at 50% of
  the circle per item. Custom angles are preferences for fitting the wheel;
  their saved values are preserved for other
  themes. The angle inspector explains this while Pie is selected.
- In Global settings → Advanced, colors have inline swatches, hex values and opacity percentages.
  Both Normal and Selected states and all gradient forms are always open.
  Choose Solid, Linear gradient or Radial gradient for background, item,
  selected-item and center fills. Solid fills keep gradient fields visible but disabled.
  Both stops have independent opacity; linear fills have a direction control. **Rotate with item** follows each
  item's outward/clockwise axes; turn off the automatic origin to set its Inline
  and Block positions from 0 to 1. See [themes](themes.md) for palette, gradient and Nix options.

The preview never executes actions. Web icons are fetched by the normal bounded
icon loader on a background worker. Artwork is cached for the current icon generation; changing icon references reloads it, while geometry, selection, color and text edits reuse it.
The preview submits the overlay's shared shapes directly to the editor's GPU
renderer. It does not rasterize and upload a bitmap for each edit. Initial icon
loading reserves space for artwork and shows each icon once its catalog is ready.
An idle window does not continuously render.

## Center actions

Click the middle of the preview or select **Assign center action…** above
the item list. Choose **Assign center action**, then edit the name, icon and
action. Each folder has its own center. Double-click the folder in the preview
or choose **Edit center action…** in its properties. **Clear center** restores
the usual Cancel or Back behavior.

Click the center or release over it to run the action. Shortcut release
follows the menu's activation mode and sticky-tap settings. Hovering never
runs a center action, even when the menu opens under the pointer.
Use the parent arrow or right-click to go back. Escape cancels the menu.

In a menu TOML file, add a center alongside the existing items. Use
`[items.center]` on a top-level folder, or `[items.children.center]` on
a folder one level deeper. Centers require a unique ID, a label and a leaf
action. They take no angle, menu shortcut or radial slot.

```toml
[center]
id = "copy-selection"
label = "Copy"
icon = "lucide:copy"
action = { type = "hotkey", keys = "Ctrl+c" }
```

For a managed menu, an override replaces the whole center. Set
`center = false` at the top level of its writable override to clear it.

## Saving and recovery

The editor footer has **Undo** and **Redo** on the left, with **Discard** and **Save** on the right. **Discard** restores menus, settings, and shortcuts to the last saved or loaded state without writing files. For a new library it restores the starter menu. Ctrl+S saves the library to its standard directory. Ctrl+N creates another menu. Ctrl+Z and Ctrl+Shift+Z/Ctrl+Y undo and redo edits. Right-click a menu to duplicate it with fresh IDs, or delete it; at least one menu remains. The changes are persisted on Save.

Saves validate the entire draft, check all loaded files for external changes, then replace each changed writable `.toml` file atomically. Managed `.nix.toml` files are never overwritten. Deleting a managed menu writes `disabled = true` to its writable counterpart; deleting an ordinary menu retains it as a `.toml.bak` file, which the loader ignores. A library save spans multiple files, so it is not a single filesystem transaction; the daemon retains its last valid configuration during invalid intermediate states. Restart the editor to reload files changed externally.

Invalid drafts stay editable. The preview uses temporary positions for conflicting angles. Errors appear in the status bar and prevent saving until repaired. The source format is declarative TOML, with no callbacks or dynamic menu factories.

## Building

For Windows, follow the [installer build instructions](releases.md#build-and-verify-the-installer).
To run the Linux editor from the repository, use the development shell.

```sh
devenv shell
cargo build -p swirl-gui
target/debug/swirl-editor
```

For a non-Nix build, use `cargo build --release -p swirl-gui` with the
workspace's X11, Wayland, xkbcommon, udev, and OpenGL development/runtime dependencies.
Install `target/release/swirl-editor` under `bin/`, `target/release/libswirl_gui.so`
under the adjacent `lib/`, and the editor desktop entry from
`packaging/desktop/`.

## Fonts

The editor, preview and menu labels use Inter. The Windows
build includes Inter Regular. The native Linux and Nix launchers select
Inter Variable. Set `SWIRL_FONT` to the absolute path of a TrueType font
to override the default.

Shortcut labels use the system monospace face selected by Fontconfig on
Linux. On Windows the editor looks for Consolas, Cascadia Mono, then Courier
New. If no usable monospace face is available, shortcuts use the interface
font. Inline symbols retain egui's two emoji fallback faces.

## Emoji icons

Enter one emoji after `emoji:`, for example `emoji:🦊`, `emoji:🇷🇸` or
`emoji:🧑🏿‍🚀`. Swirl uses the same bundled [Twemoji SVG artwork](../assets/twemoji/README.md)
in the editor preview and the live wheel on Linux and Windows. These icons
work offline and keep their original colors. The optional emoji presentation
selector does not affect matching. Swirl shows its standard fallback icon if
the catalog has no artwork for the complete sequence.

## Inspector and settings

Select an item in the tree or canvas to edit it in the right inspector. **Action** contains its name, icon, action and menu shortcut; **Placement** contains automatic/custom angles; **Advanced** contains its stable identifier. **Choose icon…** opens the existing icon chooser. The inspector’s overflow menu and the item’s right-click menu contain structural actions. Select a menu in the tree or breadcrumb to edit its name, identifier and conditions. **Open this menu's settings** opens all of its menu-specific controls.

**What it does** shows the action type and its fields. For Command actions, enter
the program and then one argument per row. Application actions offer an
installed-application picker. **Technical details** shows the desktop
entry ID on Linux or the Start menu shortcut or executable on Windows. **Placement** switches between Automatic and Custom. Click or drag the
dial, or edit the number, to set a custom angle. Angles follow the menu
convention: 0° right, 90° down, 270° up.

For desktop-wide shortcuts, open **Settings → Global settings → Interaction** on
Windows, X11 or a Wayland compositor with `xx-hotkey-v1`. **Default menu** starts
with Ctrl+Alt+Space. **File drag menu** starts unbound. Select the current
shortcut, then **Record shortcut**. A selected combination inside the popup
can be replaced. Escape cancels recording. **Apply** updates the local
`shortcuts.toml` without dropping entries for named menus. See
[global shortcuts](../README.md#global-shortcuts) for the file format.

In **Keyboard**, choose **Record** and press a key. The binding is read-only; **Clear** removes it. Menu shortcuts accept one printable non-digit character, F1–F24 on Windows, F1–F35 on Linux, or Super. Escape cancels recording. Modified combinations are reserved for global shortcuts and keyboard actions. Wheel to zoom, drag empty space to pan, or use the zoom controls and **Fit** below the preview.

For **Keyboard shortcut** and **Keyboard macro** actions, choose **Record keys…**.
Shortcuts record one combination, including Super. Macros record individual
key-down and key-up events, including modifier keys, in native event order.
**Use recording** replaces the action. Cancel or Escape leaves it unchanged.
Recording never executes actions. Stopping or losing focus appends releases for
any keys still held.

For **Paste text**, choose **Record** next to **Paste shortcut** and press the
key combination the target application uses to paste. The editor updates the
shortcut in place. Escape cancels recording.

Recorded macros insert a **16 ms pause after every key event**, including the final release. **Use recorded timing instead of 16 ms pauses** preserves event intervals (up to 10 seconds each and 30 seconds total). Capture reserves room for releases within the 128-step limit (64 key events plus waits).

Macro rows can be dragged by their handles, removed, or added. Each key has a **Record** button to replace it with one key; waits remain numerically editable. Keycaps distinguish recorded keys from the down/up labels and controls. The recorder and macro list scroll independently. Escape cancels full recording, but can itself be captured by the single-key recorder.

Click the **Settings** icon next to **About** in the toolbar. The leftmost sidebar lists **Global settings** followed by each menu in library order. Switching tabs updates the settings and preview while keeping your place in the editor. On narrow windows the categories appear above the form.

Under **Global settings**, **Appearance** contains the preset, labels and visual item size. **Advanced** contains colors, gradients, geometry and effects. Both tabs preview the global appearance. **Interaction** contains folder travel, gesture controls and the default-menu choice.

**Open this menu's settings** in the inspector jumps straight to that menu in the same sidebar. **Opening** contains the opening modes, behavior toggles and position. **Appearance** and **Advanced** offer the same visual controls as global settings. Each menu can change individual values and continues to follow global settings for the rest. **Use global appearance** clears this menu's appearance overrides. **Restore defaults** in **Opening** resets opening behavior and position. Name, identifier and conditions remain in the editor inspector.

**Apply** saves the whole draft, including pending menu edits, just like Ctrl+S.
**Discard** in the settings footer reverts edits made since opening settings or the last successful
save. It preserves earlier unsaved menu edits. **Back to editor** keeps the
draft, selected item and inspector tab.

Both settings scopes share undo and redo. New menu, Delete and Backspace
shortcuts are inactive in settings. You can move the preview camera without
selecting or repositioning menu items.

**Hold and steer** and **Confirm on release** use the release event from the
opening shortcut. See [desktop shortcuts](../README.md#wayland-desktops-and-shortcuts)
for how to set up a binding that sends it. With **Anchor rings** enabled,
return the pointer through the center after opening a folder, then steer
toward an item in the new ring.

Padded 128px square theme cards illustrate each preset in one flowing row, wrapping only when the available width requires it. Preview artwork keeps its original scale and is constrained to the area above its label. System icons automatically follow the desktop icon theme. Lucide references and explicit image artwork keep their own sources.

Advanced uses always-open color and gradient cards, followed by size, spacing and effects. Wider forms use two columns. Edit colors by hex value or opacity. Each reset restores the inherited value. In a menu's gradient controls, **Use global** inherits the global fill and **Solid** uses the palette color. Opening either settings scope preserves the loaded values.

In a menu’s **Show when** section, **Desktop** offers application, window title, and screen conditions. Menus without conditions show **Always**. **Add condition** reveals the rule fields.

Choose **File selection** to make the menu available to file drags and explicit file opens. Choose **Specific types** and check each required kind to match a mix such as images and videos. Choose **All files** to accept any selection. File menus pass the selected paths to their Command actions. Switching back to **Desktop** brings back any saved desktop conditions. See the [file-menu rules](file-menus.md).

Choose a menu in the settings sidebar and select **Opening** to set its opening mode. Hover or focus a distance control to display its radius on the canvas. These guides are editor-only.

In the menu inspector, **Show when → Desktop** offers a **Monitor** dropdown. Choose a connected monitor to limit the menu to that display. **Any monitor** uses the same relative area on every monitor. Swirl keeps the name of a saved monitor even if it is disconnected.

Under **Add condition**, enable **Screen area** and choose **Whole screen**, one of the four halves, or **Custom area**. For a custom area, enter **Left**, **Top**, **Width**, and **Height** as percentages or click **Select on screen** and drag a rectangle. Release to update the draft, or press Escape or right-click to cancel. The rectangle stays within the monitor where the drag starts. Selecting a rectangle with **Any monitor** leaves that choice in place. TOML stores each coordinate as a fraction from 0 to 1.

Hover **Match all of these** for wildcard matching help.

Drag an item above or below a row to reorder it; a line marks the insertion point. Drop onto the middle of a folder row to move inside it.

The icon chooser displays visual quick choices. **Browse Lucide icons…** opens
a searchable, paginated font gallery of all bundled Lucide names and aliases.
Selecting an icon stores a reference such as `lucide:rocket`. These menu icons
follow the configured normal and selected icon colors, and work without
installed icon themes or network access.

![Choose a Lucide icon in the editor](editor-previews/lucide-picker.png)

**Browse system icons…** shows searchable thumbnails for installed PNG, SVG,
JPEG, WebP, and JPEG XL icons from XDG icon directories and pixmaps. This
includes user themes. Hover a thumbnail to see its path. Selecting it saves
that path as the icon reference. Discovery and decoding run off the UI thread.

Editor controls use the bundled Lucide icon font. Toolbar actions, folder disclosure, zoom controls, removal buttons, and macro drag handles scale with the interface and follow its interaction colors. Icon-only controls have descriptive tooltips and accessible names. Menu artwork uses each item's configured icon source. The font version and license are recorded in `assets/fonts/lucide/`.

Validation and file/save errors appear in a full-width banner above the footer. Validation messages include the menu/item breadcrumb and stable IDs. **Show item** returns to the editor, selects the affected item and reveals it in the tree. Operational errors can be dismissed. Nested invalid keyboard actions retain their exact menu path.

## Desktop settings checks

Use Ctrl+Page Up and Ctrl+Page Down to cycle through visible settings
categories when focus is outside text fields and popups.

On Linux, run the Appearance page regression test in light and dark mode
at 100% and 150% scaling with bundled fonts and animations disabled.

```sh
cargo test --locked -p swirl-editor --lib --features visual-tests settings_visual_matrix
```

On NixOS, run this inside `devenv shell`. For intentional visual changes,
prefix the command with `OVENLING_UPDATE_GOLDENS=1`, review the four images
in `crates/swirl-editor/tests/visual/`, then rerun without the variable.
