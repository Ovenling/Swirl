# egui rendering

Swirl's default overlay is composed with egui 0.33.3. The daemon draws the
connected circular items, selection colors, icons, center labels, folder
markers, ancestor paths, and back cues through an egui `Context` and `Painter`. No feature flag
or configuration change is needed.

## Integration boundary

- `swirl-core` owns selection geometry, hysteresis, navigation, and the
  press–steer–release state machine. egui receives the resulting scene; widget
  hit testing does not replace the radial gesture rules.
- On Windows, `overlay/windows.rs` renders the same scene for the monitor
  under the pointer at its current DPI. The menu and editor use wgpu with
  Direct3D 12 on hardware adapters. The menu presents premultiplied alpha
  through DirectComposition. The editor uses its native winit window.
  The shared `ovenling-windows` crate provides the D3D12 presenter,
  composition target and layered bitmap. Both views retain CPU copies of egui texture changes so that the same frame can
  be painted in software if device creation or presentation fails. The CPU
  paths use a layered window and softbuffer respectively.
- The daemon and editor run in separate processes. The private library is
  `swirl_gui.dll` on Windows and `libswirl_gui.so` on Linux. It shares code
  and embedded assets. Each process owns its own renderer and state.
- On X11, `overlay/x11.rs` uses `ovenling-x11` for a small transparent
  window and a separate input target for XDND.
- On Wayland, the daemon uses `ovenling-wayland` for bounded event dispatch.
  `overlay.rs` owns Smithay layer-shell surfaces, output discovery,
  keyboard focus, modal input shields, double buffering, frame callbacks,
  presentation feedback, and the hide-before-action gate.
- `overlay/egui_renderer.rs` composes the scene and caches texture handles for
  the current immutable menu/icon snapshot, path, and output scale.
  Native output scale is supplied through `ViewportInfo`, independently of
  egui's user zoom.
- Swirl exposes `ovenling_crossplatform::painter` as `egui_shm`. It
  rasterizes egui triangles into premultiplied BGRA buffers on the CPU.
  It supports the clamp-to-edge nearest and linear textures used by the
  scene and rejects GPU paint callbacks. Uploads precede painting and
  texture frees follow it. Shared triangle edges have exclusive coverage.
- `cosmic-text` shapes bounded, grapheme-ellipsized labels with the face
  selected by `SWIRL_FONT` or the bundled Inter Regular. The overlay and
  preview use the same label renderer. Their alpha masks and the prepared
  pixels of SVG and PNG icons become egui textures.

On Wayland, each connected output has a drawing surface. Menu geometry stays in the
starting output's logical coordinate space; each renderer clips and translates
its portion using that output's position and scale. Dragged nodes, submenus,
and ancestor lines can therefore cross monitor boundaries. On the software
path, secondary surfaces start with a transparent one-pixel input shield.
They process texture changes but allocate two full-size drawing buffers only
when egui produces geometry on that output. They keep those buffers until
closing so that a node moving off the output leaves no trail. Input is
released only after every output presents its hidden frame.
At that point the secondary drawing pools are released. The primary buffers,
secondary layers and transparent pixels remain available for warm reopening.
Offscreen tests cover all four directions at 1x and 2x scale. Check live
presentation separately on a multi-monitor desktop.

On the primary Wayland output the software renderer tracks the bounds of the
clipped triangles in each SHM buffer. It clears a buffer's old pixels before
reuse and reports the union of the previous and current visible bounds to
the compositor. This covers moving submenu centers and ancestor paths even
when consecutive frames use different buffers. Secondary outputs with
visible content and the experimental GPU path still use full-output damage.
Ring openings fade over 150 ms at compositor frame
cadence. Node positions and radii ease toward their targets with a 45 ms time
constant, then snap at subpixel tolerances to stop idle repainting. Dragged
nodes track the pointer directly; neighbors expand toward it, the center
contracts, and back nodes grow on approach. Item/back diameters are 64 logical
pixels, with an 88 pixel center. Ring radius grows with item count, and edge
padding includes hover expansion. Once settled, rendering stops until the
scene changes. Gesture pauses
use a deadline only while a folder stroke is pending; there is no idle polling.

The wedge renderer in `overlay/reference_renderer.rs` is available only
under `cfg(test)`. The runtime overlay uses the connected-node layout.

## Verification

Run in the project development shell:

```console
cargo test --workspace --all-targets --locked
cargo clippy --workspace --all-targets --locked -- -D warnings
python3 -B -m unittest discover -s tests/latency -p 'test_*.py'
cargo build --workspace --release --locked
```

The egui tests cover premultiplied blending, shared-edge seams, clip rectangles,
integer scaling, texture patches and releases, invalid inputs, label ink
placement, and replacing textures when menu identity, ring, or scale changes.
Connected-node scenes cover 1, 2, 4, 8, 9, 16, and 32 items at scales 1, 2, and 3,
as well as nested rings and prepared icons. Repeated selection changes must
reproduce the same pixels without stale highlights or accumulated alpha.

To export the actual software-rendered fixtures as PNGs:

```console
SWIRL_RENDER_FIXTURES=/tmp/swirl-egui-fixtures \
  cargo test -p swirl-daemon --lib egui_connected -- --nocapture
```

For compositor coverage, run the [development checks](../README.md#development-checks).
The [opening benchmark](../scripts/benchmark_opening.py) measures presentation
latency in a running Hyprland session with an isolated 20-item menu. Use a fresh
output directory outside the checkout for each run.
