# File drag menus

Start dragging files, then tap a shortcut bound to `swirl show`. The same
shortcut opens your default regular menu when you use it without a drag.
Keep the drag button held as you steer. Move into a chooser sector to open
its wheel, then release over an action to run it. The center shows the action
and its file count before you release. Drop on an assigned center to run
its command. An unassigned center still cancels the drop. Swirl accepts the
drop as a copy operation so the file manager keeps the originals in place.

For a file drag, Swirl waits invisibly for up to 16 ms. It opens the matching
wheel as soon as the file list arrives. If no matching files arrive in time,
nothing opens. Paths passed with `swirl files` bypass this wait.

## Windows

Create a [file menu](#define-a-file-menu) and a
[global shortcut](../README.md#global-shortcuts). Swirl starts listening at
sign-in by default. To [start it manually](releases.md#windows-x64), press
**Win+R** and run `%LOCALAPPDATA%\Programs\Swirl\swirld.exe`.
While dragging local files with the left mouse
button, press the shortcut and move onto an action. Swirl accepts Windows
OLE drops that offer a list of file paths and permit a copy operation.
Release over the action to pass the paths to the configured program.
Virtual items without local paths are unsupported.

To choose with the keyboard, pass each absolute path as its own argument.

```powershell
& "$env:LOCALAPPDATA\Programs\Swirl\swirl.exe" files -- 'C:\Pictures\Photo 1.jpg' 'C:\Pictures\Photo 2.jpg'
```

## X11

Start dragging files, invoke `swirl show` or `swirl drag` and move over the wheel.
Swirl requests a local URI list from the XDND source to choose a menu before
the drop. The source must be able to supply the list while dragging. If the
source grabs the keyboard, use a window-manager binding or invoke the command
externally.

## Wayland

Swirl gets the selection from the Wayland drag source. In the Hyprland
demo, Nautilus offered both files while the pointer was still stationary.
If your setup requires pointer motion, keep moving the files as you press
the shortcut so the source sends its offer in time.

### Bind the shortcut

Choose an available press binding. With Hyprland Lua, bind a keyboard
shortcut with this definition.

```lua
hl.bind("F10", hl.dsp.exec_cmd("swirl show"), { dont_inhibit = true })
```

With legacy Hyprland configuration, use the corresponding press binding.

```ini
bindp = , F10, exec, swirl show
```

For a programmable mouse, map the side button to emit a keyboard key and
bind that key. This binding uses Linux `KEY_HENKAN` as an example.

```lua
hl.bind("code:100", hl.dsp.exec_cmd("swirl show"), { dont_inhibit = true })
```

Hyprland 0.57.2 ends the drag when any mouse button is
released, so a direct `mouse:275` binding ends the gesture when you release
the side button. [Hyprland's drag event handler](https://github.com/hyprwm/Hyprland/blob/v0.57.2/src/protocols/core/DataDevice.cpp#L548-L553)

A shortcut bound to `swirl show <menu-id>` targets one regular or file
menu. For a file menu, its rule must match the entire drag selection.
If the rule fails, Swirl cancels the wheel. You can bind separate shortcuts
to menus that accept the same file types. For example, if you have the demo
`file-images` menu and the `image-workflows` menu shown below, bind each to
its own key.

```lua
hl.bind("F8", hl.dsp.exec_cmd("swirl show file-images"), { dont_inhibit = true })
hl.bind("F9", hl.dsp.exec_cmd("swirl show image-workflows"), { dont_inhibit = true })
```

A binding to `swirl drag` only opens a wheel for a matching file offer.

A file-manager action can also pass paths or local `file://` URIs for
keyboard navigation. Use the file manager's multiple-selection argument
expansion so each path reaches Swirl as a separate argument.

```sh
swirl files -- '/absolute/path/My photo.jpg' 'file:///absolute/path/clip.mp4'
```

## Define a file menu

Select a menu in the editor and choose **Show when → File selection**.
Choose **Specific types** and check each kind the selection should include,
or choose **All files**. Save to apply the rule.

In the [TOML menu library](../README.md#configuration), the same rule uses
`[fileSelection]`. The supported kinds are `image`, `video`, `audio`, and
`other`. Swirl classifies files by their extension. Unrecognized extensions
and names without one count as `other`.

```toml
id = "image-workflows"
label = "Images"

[fileSelection]
kinds = ["image"]

[[items]]
id = "prepare-menu-photos"
label = "Prepare menu photos…"
icon = "lucide:crop"
angle = 0

[items.action]
type = "exec"
argv = ["dough-factory", "/absolute/path/to/prepare-menu-photos.doughfactory"]
```

File-menu leaves, including [center actions](editor.md#center-actions) on
the menu and its folders, use `exec` actions. Swirl appends the selected absolute
paths as separate process arguments after the configured `argv`. The
invoked application or script handles processing and output locations.
Swirl launches it after the drop or keyboard confirmation.

A single-kind rule opens directly when it covers the whole selection.
When several menus cover only parts of the selection, Swirl opens a chooser
with the number of files for each menu. Files without a matching menu still
count toward the selection total. Each submenu keeps its configured angles
and order, and its command receives only its own files.

`kinds = ["image", "video"]` matches a selection containing both kinds and
no additional kinds, so a dedicated mixed-media menu opens ahead of the
automatic chooser. If multiple equally specific rules match the whole
selection, the chooser lists each matching menu.

Use `[fileSelection]` with `all = true` to offer actions that take every
file. When Swirl shows partial matches, the chooser includes a sector
like **All 5 files** if such a menu exists.

### Dough Factory

The example opens a saved `.doughfactory` recipe in the Dough Factory
editor with PNG or JPEG inputs. Add a Crop node and connect it to the
Preview and Export branches to review framing before export. Dough Factory
supports interactive PNG and JPEG export and reviewed batch runs. Use an
external command for immediate WebP export with the current Dough Factory
version.

## Try the Hyprland and Nautilus demo

1. Copy the [image, video, and archive menus](../data/file-menus-demo) into
   your menu library and replace `/absolute/path/to/actions.py` in each
   file with the absolute path to the sample script. Run `swirld --check`
   to validate the library. The sample needs Python 3 and FFmpeg with the
   relevant encoders on the daemon's `PATH`.
2. Bind `swirl show` to a key or a side button mapped to a keyboard key.
   Tap it before starting a drag to check that your regular wheel opens.
   Press Escape to close it. In Nautilus, select one image and one video
   with an audio track. You can make disposable inputs using the commands
   below.
3. Start dragging either thumbnail, tap the shortcut, move into
   **Videos (1)** and then right toward **Extract audio**. Release over
   the action. For `clip.mp4`, look for `clip-extracted.wav` beside it.
   Both input files should still be in the folder.
4. Repeat and release in the center after entering **Videos (1)**. No
   new file should appear. A successful second extraction produces
   `clip-extracted (2).wav`.

```sh
demo=$(mktemp -d)
ffmpeg -hide_banner -loglevel error -f lavfi -i color=c=teal:s=320x240 \
  -frames:v 1 -threads 1 "$demo/photo.jpg"
ffmpeg -hide_banner -loglevel error -f lavfi -i color=c=orange:s=320x240:r=24 \
  -f lavfi -i sine=frequency=440 -t 2 -c:v libx264 -pix_fmt yuv420p \
  -c:a aac "$demo/clip.mp4"
nautilus "$demo"
```

The sample actions create separate outputs beside the inputs and choose
unique names on collisions. Resize exports a PNG within 1600×1600 without
upscaling. Extract audio writes the first audio track as WAV. Create archive
accepts regular files and writes a ZIP beside the first selected file.

Verify that the wheel opens without a drag and that a mixed drag opens
the file chooser even when the pointer is stationary. Check that extraction
produces a WAV without changing either input. Cancel in the center and
confirm that no output is created.

The drag needs a compositor that negotiates Copy with Swirl. A Hyprland
0.57.2 build with drag-action negotiation works for this demo. Upstream
0.57.2 can report Move for a source that offers both Move and Copy, which
prevents Swirl from using that offer. [Hyprland's original action selection](https://github.com/hyprwm/Hyprland/blob/v0.57.2/src/protocols/core/DataDevice.cpp#L84-L98)
