# Swirl

> [!NOTE]
> This project is made with AI.

> [!WARNING]
> This project is still in early development. Bugs, incomplete features, and
> breaking changes are likely before 1.0.

[Releases and installation](docs/releases.md) · [NixOS](#install-on-nixos)

A radial command menu for Linux (X11 and Wayland) and Windows, with a visual egui
editor, keyboard and gamepad navigation, application conditions and themes.

![Swirl’s menu editor with a radial menu preview between the item list and action settings](docs/images/screenshot.webp)

The tray icon opens the default menu while Swirl is running. Right-click for **Settings**, **About Swirl** or **Quit Swirl**. Linux requires a StatusNotifierItem host with menu support.

## Windows

Install the [Windows x64 package](docs/releases.md#windows-x64). Open
**Swirl Settings** from Start or use the optional desktop shortcut to edit
menus. An empty library starts with Files, Notepad, Calculator and Edit menus.

On the final screen, **Add a shortcut to the desktop** is checked by default. The setup wizard starts Swirl immediately and registers it for future sign-ins. Swirl listens for [global shortcuts](#global-shortcuts) in the background.
Press **Ctrl+Alt+Space** to open the wheel.

To open the wheel manually, press **Win+R**, enter
`%LOCALAPPDATA%\Programs\Swirl\swirl-launcher.exe` and press **Enter**.
Press **Escape** to dismiss the wheel. Swirl keeps listening until you
quit or sign out.

The command-line tools live in `%LOCALAPPDATA%\Programs\Swirl`. For example,
open a PowerShell prompt and run the following commands.

```powershell
$bin = "$env:LOCALAPPDATA\Programs\Swirl"
& "$bin\swirl.exe" show
& "$bin\swirl.exe" status
& "$bin\swirl.exe" cancel current
```

### Global shortcuts

Press **Ctrl+Alt+Space** to open the default menu. The **File drag menu**
starts unbound. In the editor, go to **Settings → Global settings → Interaction** on
Windows, X11 or Wayland compositors advertising `xx-hotkey-v1`. Click a binding
or **Unbound**, then **Record shortcut**. Escape cancels recording. Choose
**Done**, then **Apply**. **Unbind** disables an action. **Restore** inherits
the managed or built-in binding. **Hold and steer** applies to the default menu.

The recorder reports conflicts before changing the binding. If a key is already in use, the existing shortcut stays in place.

The daemon needs to be running. Other desktops hide these controls and
ignore the shortcut files. Existing compositor commands and portal bindings
remain independent. Avoid assigning the same combination twice.

Use `%APPDATA%\ing.ovenl.swirl\shortcuts.toml` on Windows or
`$XDG_CONFIG_HOME/ing.ovenl.swirl/shortcuts.toml` on Linux. This example
binds one key to each action.

```toml
[[bindings]]
shortcut = "Ctrl+Alt+Space"
hold = true

[[bindings]]
shortcut = "Ctrl+Alt+D"
drag = true
```

Add `menu = "main"` to target a specific menu. Without it, the shortcut
uses application conditions or the default menu. With `hold = true`, hold
the trigger key, steer to an item and release to select it. A menu can
require a click. Omit `hold` for a press shortcut with click or keyboard
confirmation. Add another `[[bindings]]` section for each additional
shortcut. Use a modifier with a single key, or a function key on its own.

Use `drag = true` to request a wheel during a file drag. This requires a file menu
and cannot be combined with `hold` or `menu`. A file with just `bindings = []`
disables every shortcut. To inherit specific groups, put `inherit = ["show", "named"]`
before the binding tables, for example when overriding only the drag shortcut.
An inherited group cannot also have its own entries.

NixOS and Home Manager write `shortcuts.nix.toml`. For example,

```nix
services.swirl.settings.globalShortcuts = {
  show = [ "Ctrl+Alt+Space" ];
  hold = true;
  drag = [ "Ctrl+Alt+D" ];
};
```

Swirl reloads saved changes. Use `swirld --check` to validate the library and
`swirl status` to check registrations. On Windows use `swirld.exe --check` and
`swirl.exe status`. Launch `swirld.exe` directly to listen without opening a menu.

### Windows actions

Application conditions use the foreground executable name, such as
`notepad.exe`, and window title. Choose a Start menu entry in the editor
or provide the program and arguments for a command. Open actions use the
Windows file association. Swirl restores focus before sending keyboard
input and stops a macro if another application takes focus. Paste actions
replace the clipboard with the configured text. See also
[dragging files on Windows](docs/file-menus.md#windows).

## Linux desktops and shortcuts

On X11, Swirl registers the configured keys directly, locates the pointer
with RandR monitor geometry and reads application conditions from the active
window. The menu works with and without a compositing manager. Compositing
enables smooth translucent edges and shadows. Keyboard actions need XTEST.
Paste uses the X11 clipboard selection. File menus use XDND. When both
displays are set, Swirl prefers the native Wayland session.

### Wayland

The native menu overlay uses layer-shell on Hyprland, Sway, Niri, KDE
Plasma/KWin, MangoWC, LabWC, and Wayfire. GNOME Shell 50 uses the optional `gnome`
daemon feature and the companion `ing.ovenl.swirl` extension. The default package keeps GNOME support
optional; it reports an actionable error on desktops without layer-shell.

Bind a desktop shortcut to `swirl show` to open your default menu for click
or keyboard confirmation. Escape cancels the menu. On Hyprland or X11, tap the
same shortcut during a file drag to open a [file-aware menu](docs/file-menus.md).
The offered files choose the wheel, and releasing them over an action runs
it on the indicated files. Use `swirl show <menu-id>` to target a specific
regular or file menu. A named file menu requires its rule to match the
entire drag selection. Use `swirl drag` for a file-only shortcut. File menus
open as soon as matching paths arrive. If none arrive within 16 ms, the
request ends without showing a wheel.

**Hold and steer** and **Confirm on release** need a shortcut that delivers
both press and release. Use the editor's default menu shortcut with **Hold and steer**
on supported compositors. On Hyprland the [compositor binding](data/hyprland/swirl.lua)
is another option, available through `services.swirl.hyprlandBinding.enable`.
Swirl also registers with the GlobalShortcuts portal on desktops that support it.

Command, desktop-entry, and open actions work across these desktops.
`swirld` sends hotkeys, macro keystrokes, and paste shortcuts on Wayland through
`zwp_virtual_keyboard_v1`. For Wayland paste, it first sets the clipboard with `wl-copy`.
GNOME and KWin generally do not advertise the virtual keyboard protocol.
These actions report a backend failure when the protocol is unavailable.
Ordinary keyboard navigation within the menu works independently.
GNOME Shell's own shortcuts remain available while the menu is active; Swirl
uses native keyboard focus without asking Shell to inhibit those shortcuts.
GNOME panels and system UI remain above the menu. GNOME and KWin release their
native windows when hiding to restore the previously focused application.

On MangoWC, LabWC, and Wayfire, application and window-title conditions use the
`wlr-foreign-toplevel-management` protocol. In Wayfire, include
`foreign-toplevel` in the existing `[core] plugins` list. The plugin is shipped
with Wayfire. MangoWC uses its read-only native IPC for cursor position.

For MangoWC 0.16.2, include the [Swirl layer rules](data/mangowc/swirl.conf) in
the compositor configuration, or enable `services.swirl.mango.enable` in Home
Manager. They keep the menu layers free of compositor effects while preserving
Swirl's own menu animation. The package also installs this example under `share/doc/swirl/examples/mangowc/swirl.conf`.

## Configuration

Run `swirl-editor`. It reads TOML files from `menus/` inside
`%APPDATA%\ing.ovenl.swirl` on Windows or `$XDG_CONFIG_HOME/ing.ovenl.swirl`
(normally `~/.config/ing.ovenl.swirl`) on Linux.

For managed installations, `name.nix.toml` provides read-only defaults.
Swirl saves only overrides in `name.toml`. Global theme, behavior, menu
order and default-menu settings use the same `config.nix.toml` and
`config.toml` pairing.

The editor saves to these locations directly. There are no Open or Save As dialogs. Create menus with **New menu**, and right-click a menu to duplicate or delete it. Duplicating generates fresh menu and item IDs. Press **Save** or Ctrl+S to persist changes. At least one menu is retained.

Swirl reads TOML menus. It leaves existing Lua files untouched and does not run scripts, callbacks or menu factories.

This example `menus/main.toml` launches Kitty on Linux. To try it on Windows,
use `argv = ["notepad.exe"]` and rename the item.

```toml
id = "main"
label = "Main"

[[items]]
id = "terminal"
label = "Terminal"
icon = "lucide:terminal"
shortcut = "t"

[items.action]
type = "exec"
argv = ["kitty"]
```

On Linux, Swirl can look up icons by theme name. On Windows it can read
icons from applications and Start menu shortcuts. Both platforms support
Lucide references such as `lucide:rocket`, emoji such as `emoji:🦊`, absolute image paths,
data URIs and HTTP(S) image URLs.
Image formats include PNG, SVG, JPEG (`.jpg` or `.jpeg`), WebP (`.webp`), and
JPEG XL (`.jxl`). For animated WebP and JPEG XL, Swirl uses the first display
frame as a still icon. Use **Browse Lucide icons…** in the editor to search all
bundled Lucide icons, or **Browse system icons…** to find installed image files.

Menu emoji use [Twemoji 17.0.3](https://github.com/jdecked/twemoji/tree/v17.0.3/assets/svg)
by Twitter, Inc., jdecked and other contributors. The original SVGs are bundled
for offline use under [CC BY 4.0](assets/twemoji/LICENSE-GRAPHICS). See the
[artwork credits](assets/twemoji/NOTICE.txt) and [catalog instructions](assets/twemoji/README.md).

Use `config.toml` to customize the defaults. This example selects the round theme.

```toml
schemaVersion = 1
defaultMenu = "main"
menuOrder = ["main"]

[theme]
preset = "round"
```

Menus are matched in `menuOrder`; unlisted files follow in filename order. The daemon reloads TOML changes and retains its last valid configuration if a draft is invalid. `swirld --check` validates the standard library. Explicit standalone TOML configurations containing `schemaVersion`, `defaultMenu` and `[[menus]]` can be checked with `swirld --check PATH.toml`.

See the [editor guide](docs/editor.md), [theme options](docs/themes.md), [TOML example settings](examples/config.example.toml), and [example menu](data/menus/main.toml).

## Install on NixOS

These steps assume an existing NixOS flake. While the repository is private,
Nix needs GitHub read access to `Ovenling/Swirl` even when using Cachix.

**Without Cachix**, go straight to the installation steps below. Nix uses
your configured caches and builds any missing packages locally.

**With Cachix**, [enable the Ovenling cache](#enable-cachix-on-nixos) first.
Then follow the same steps. On x86-64 Linux, Nix can download a matching
build. Keep the app’s pinned inputs to maximize cache hits.

Add this input at the top level of your system’s `flake.nix`.

```nix
inputs.swirl.url = "github:Ovenling/Swirl/v0.1.1";
```

Bind the inputs in your existing `outputs` function with
`outputs = inputs@{ nixpkgs, ... }: ...`. Add the following entries to
your host’s `nixpkgs.lib.nixosSystem` module list, keeping your other modules.

```nix
modules = [
  ./configuration.nix
  ({ pkgs, ... }: {
    environment.systemPackages = [
      inputs.swirl.packages.${pkgs.stdenv.hostPlatform.system}.default
    ];
  })
];
```

From the flake directory, replace `HOST` with the name under
`nixosConfigurations` and apply the configuration.

```sh
sudo nixos-rebuild switch --flake .#HOST
```

Keep the updated `flake.lock`. Open **Swirl Settings** from the application menu.

This installs the standalone package. If you want Nix to manage menus and
startup, use the Swirl module instead. It changes the package’s autostart
setting, so Nix may need to build that variant locally.

### Enable Cachix on NixOS

This optional step trusts Ovenling’s signing key system-wide. Do it once
for all Ovenling apps. Add these settings inside `configuration.nix`,
appending to existing lists if present. The cache is public and needs no token.

```nix
nix.settings.substituters = [ "https://ovenling.cachix.org" ];
nix.settings.trusted-public-keys = [
  "ovenling.cachix.org-1:vqCffyVwImYT90BabnmfjphNsqCeiFj7KHYtrf/by10="
];
```

Before adding the app, rebuild with your host name and check that both
the URL and the signing key appear in the output.

```sh
sudo nixos-rebuild switch --flake .#HOST
grep -F ovenling.cachix.org /etc/nix/nix.conf
```

## NixOS and Home Manager

For `x86_64-linux` and `aarch64-linux`, `packages.<system>.default` and
`packages.<system>.swirl` select the same package. The corresponding
`apps.<system>.default` and `apps.<system>.swirl` run `swirld`. The flake
also provides `swirl-gnome` and `gnome-shell-extension-swirl`. A standalone profile
installation starts the daemon at graphical login and seeds **Open Home** only
when no TOML library exists.

### NixOS

With Swirl in your flake inputs, import the module in your system configuration.
The module is disabled by default. This example enables it for graphical
X11 and Wayland sessions.

```nix
{
  imports = [ inputs.swirl.nixosModules.default ];
  services.swirl.enable = true;
}
```

`nixosModules.swirl` is the same module. It installs Swirl and manages
`ing.ovenl.swirl.service` in each user's systemd manager. The module disables
the package's own autostart. The default **Open Home** action uses the home
directory of the signed-in user. For GNOME Shell 50, `services.swirl.gnome.enable`
also installs the extension. Each user can enable it in GNOME Extensions.

The module places read-only settings and menus in `/etc/xdg/ing.ovenl.swirl/`.
Swirl looks for a managed library in the first matching absolute directory in
`XDG_CONFIG_DIRS`, which defaults to `/etc/xdg`. A per-user `config.nix.toml`
takes precedence over that library. Ordinary per-user TOML files remain
writable overlays. A NixOS switch that changes settings or menus triggers a
user service restart. Run `swirld --check` to check the effective library.

### Home Manager

Choose Home Manager for per-user configuration and compositor integration.
`homeManagerModules.default` and `homeManagerModules.swirl` are aliases.
Both modules support `services.swirl.package`, `settings`, `gamepad.enable`,
and the `gnome` options. The same settings block works on NixOS.

```nix
{
  imports = [ inputs.swirl.homeManagerModules.default ];
  services.swirl = {
    enable = true;
    settings = {
      defaultMenu = "main";
      menus = [{
        id = "main";
        label = "Main";
        items = [{
          id = "terminal";
          label = "Terminal";
          action = { type = "exec"; argv = [ "kitty" ]; };
        }];
      }];
    };
  };
}
```

Home Manager generates `config.nix.toml` and `menus/<id>.nix.toml` and manages
`ing.ovenl.swirl.service`. The service uses `graphical-session.target` outside
Hyprland. When the Home Manager Hyprland module is enabled, it uses
`hyprland-session.target` and retains the Hyprland binding by default. Other
desktops configure their own shortcut.
On X11, import `DISPLAY` and, if needed, `XAUTHORITY` into the systemd user manager.
On Wayland, the session launcher must import its environment into the user systemd
manager, including `WAYLAND_DISPLAY` and the desktop IPC socket variables
(`SWAYSOCK` or `NIRI_SOCKET` where applicable).

The optional compositor integrations default to `false`. Enable only the ones
for compositors managed by Home Manager:

```nix
services.swirl.hyprland.enable = true; # Requires enabled Hyprland with configType = "lua"
services.swirl.mango.enable = true;    # Requires imported Mango hmModules.mango and enabled Mango
services.swirl.wayfire.enable = true;  # Requires enabled Wayfire
```

Hyprland adds [exact menu layer rules](data/hyprland/layer-rules.lua) suppressing
compositor animations for `swirl` and `swirl-blocker`, independently of
`hyprlandBinding.enable`. Mango adds the [shipped layer rules](data/mangowc/swirl.conf)
to suppress compositor animations, blur, and shadows. When Mango's systemd
integration is enabled, it also ensures Mango emits its existing session-startup
hook, preserving your startup commands and environment-variable list. Swirl can
discover Mango's socket by the Wayland server PID, so importing
`MANGO_INSTANCE_SIGNATURE` is optional.

Wayfire adds the bundled `foreign-toplevel` plugin before your existing plugins
for application/window-title conditions; it does not need Wayfire IPC plugins or
`WAYFIRE_SOCKET`. Existing compositor settings and shortcuts are preserved.
Sway, Niri, Plasma/KWin, and LabWC need no additional Swirl-specific rules.
For manually managed Hyprland Lua configurations, use the same layer-rule file;
the package installs it under `share/doc/swirl/examples/hyprland/layer-rules.lua`.

For GNOME Shell 50, add `services.swirl.gnome.enable = true;`. This selects
the daemon with GNOME support, installs the companion extension, and enables
`ing.ovenl.swirl` through Home Manager's dconf settings. If overriding
`services.swirl.package`, choose a build containing `swirl-daemon/gnome`.
For manual installation use the `swirl-gnome` and `gnome-shell-extension-swirl`
packages and enable the extension through GNOME Extensions. Newly installed
extensions may require a new login before Shell discovers them.

The editor writes only the matching ordinary `.toml` overlays, so Nix-owned
files remain immutable. Missing keys continue to inherit the managed value;
deleting a managed menu writes a small `disabled = true` overlay. `configFile`
for authored Lua is temporarily disabled.

## Build and run on Linux

```sh
devenv shell -- cargo build --release --workspace --locked
# Optional GNOME daemon build:
devenv shell -- cargo build --release --workspace --locked --features swirl-daemon/gnome
devenv shell -- target/release/swirl-editor
```

In an X11 or Wayland session, `swirl show`, `swirl --dmenu`, and `swirl demo` use the
running daemon or start it on demand. When the CLI needs to start the daemon, it
tries the installed `ing.ovenl.swirl.service` user unit first and starts
the bundled `swirld` directly if the service is unavailable. Both startup paths
use `control.sock` and `dmenu.sock` under `$XDG_RUNTIME_DIR/ing.ovenl.swirl/`.
Use `swirl status` and `swirl quit` to query or stop a running daemon. You can
also run `swirld` in the foreground. The editor works independently and never
executes preview actions.

GlobalShortcuts portal bindings and gamepad activation require a daemon already
running. Enable the user service at graphical login to use those inputs before
the first CLI command.

The overlay retains its custom Wayland protocol handling and egui software
renderer. The editor uses egui/OpenGL. See the [rendering notes](docs/rendering.md).

## Temporary selection menus

Use `swirl --dmenu` to open a temporary menu and print the selected choice.

```sh
printf '%s\n' 'Open File' 'Copy Path' 'Paste' | swirl --dmenu
swirl --dmenu choices.txt
swirl --dmenu --json choices.json
swirl --dmenu --toml choices.toml
```

Without a format flag, Swirl reads one plain text choice per line. It skips
blank lines, trims surrounding whitespace, and prints the selected label.
With `--json` or `--toml`, menus support the same fields, including `icon`,
`shortcut`, and `children`, and print the selected item's `id`. TOML uses
`[[items]]` for menu items and `[[items.children]]` for submenu items.
All three modes read from stdin if you omit the path. The value `-1` is
reserved for cancellation.

## Development checks

After building the Linux workspace, run
`devenv --profile native-tests shell -- bash tests/x11.sh target/debug`
to exercise two RandR monitors, Escape, a keyboard selection, a pointer action
and hold-and-steer release on a private X11 display.

```sh
devenv test
devenv shell -- dev-test
devenv shell -- dev-lint
devenv shell -- dev-fmt
devenv shell -- dev-check
nix flake check path:. --no-update-lock-file
```

The focused integration check evaluates real pinned Home Manager and Mango
modules, executes the generated Hyprland Lua against the rule-registration
contract, and validates Mango syntax with its parser. It does not launch a desktop
or build the application:

```sh
devenv --profile module-tests shell -- dev-test-integrations
```

`dev-test` runs the Rust workspace tests, Python latency tests, and compositor
fixture isolation/deadline tests. `dev-lint`
checks formatting and Clippy; `dev-fmt` applies Rust and Nix formatting.
`dev-check` runs lint and tests together. The flake retains the package build
and installation check, including packaged Wayland validation.

The standalone `devenv.nix`, `devenv.yaml`, and CLI-generated `devenv.lock` own
the development environment. `devenv.yaml` pins nixpkgs to the same revision
as `flake.lock`; keep that alignment explicit when updating dependencies.
The flake provides packaging and installation interfaces. Development commands
use `devenv shell -- <command>`. Entering the shell does not build, test, or
launch the application. `devenv test` checks tool and native dependency
availability without compiling the application. Use `devenv shell` for an
interactive session.

The optional `native-tests` profile supplies private compositor dependencies.
It runs Sway headlessly, Niri/LabWC/Wayfire inside an owned headless Sway,
Plasma/KWin on a private virtual output, MangoWC in a software-rendered virtual
GPU guest, and GNOME Shell 50 headlessly with its own extension copy. All sessions use
private runtime/config/data directories and D-Bus; no host desktop or extension
settings are changed. Run the default desktop matrix and the optional GNOME
case after building the corresponding daemon:

```sh
devenv shell -- cargo build --workspace --locked
devenv --profile native-tests shell -- dev-test-compositors --output /tmp/swirl-compositors
# Run just the additional compositors:
devenv --profile native-tests shell -- dev-test-compositors --compositor labwc wayfire mangowc --output /tmp/swirl-extra-compositors
devenv shell -- cargo build --workspace --locked --features swirl-daemon/gnome
devenv --profile native-tests shell -- dev-test-compositors --compositor gnome --output /tmp/swirl-gnome
```

Each output directory must be new and outside the source checkout. Mango's
software-only VM requires an unprivileged x86_64 host and about 2 GiB of guest
RAM, has no networking, and exports
only the immutable Nix store and its own test directory. Its compositor and VM
tools use the separately pinned `native-compositors` development input; the
application toolchain and packaging retain their shared `nixpkgs` pin.

The harness checks readiness, native
surface roles, rendered pointer coordinates, keyboard activation and Escape,
repeated activation, pointer action execution, focused-application conditions,
focus restoration, and GNOME lock/unlock and extension-loss cleanup.
It records screenshots, protocol logs, and JSON results. These
single-output software-rendered sessions do not qualify physical GPUs,
fractional scaling, monitor hotplug, or each desktop's shortcut portal.
The GNOME lock checks exercise Shell's lock-mode transition in a private
headless session; they do not test display-manager authentication or suspend.
The KWin fixture uses an observer loaded only into its owned compositor to
copy the actual QPainter virtual framebuffer; the pinned KWin's screenshot
service requires EGL. The observer leaves rendering and presentation feedback
unchanged and writes only to the private runtime directory.
