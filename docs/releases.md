# Swirl releases

GitHub Releases provides x86-64 packages for Debian 13, Ubuntu 26.04, Fedora 44
and [Windows](#windows-x64).
Use the package that matches your distribution and release. For a downloaded DEB,
run `sudo apt install ./<file>.deb` with the actual filename. For an RPM, use
`sudo dnf install ./<file>.rpm`. The release manifest identifies each target,
source commit and package checksum. The SPDX SBOM describes the release source.

You can verify a downloaded package using `gh release verify-asset TAG FILE -R
OWNER/swirl` or check all downloaded files against `SHA256SUMS`.

GitHub provides the tagged application source as ZIP and tar.gz downloads.
These generated downloads are outside the release manifest and `SHA256SUMS`.

## Windows x64

Download `Swirl-VERSION-x64-setup.exe` from the same release as the Linux
packages. The installer is unsigned. Verify it against `SHA256SUMS` or with
`gh release verify-asset` before running it.

Setup installs Swirl in `%LOCALAPPDATA%\Programs\Swirl` for the current account.
Setup leaves PATH unchanged. **Swirl Settings** is the
only Start menu entry. It and the optional desktop shortcut open the editor.
Menus and settings live under `%APPDATA%\ing.ovenl.swirl`. Swirl creates
a starter menu on first use when the library is empty.

On the final screen, **Add a shortcut to the desktop** is checked by default. The wizard starts `swirld.exe` in the background immediately without opening a wheel.
Silent setup (`/S`) skips the immediate launch. Both modes register Swirl for future sign-ins.
Upgrades restore a missing sign-in entry. Press **Ctrl+Alt+Space** to open the wheel.

To open the wheel manually, press **Win+R** and run
`%LOCALAPPDATA%\Programs\Swirl\swirl-launcher.exe` to open the wheel.
Press **Escape** to dismiss it. The background process keeps listening
for shortcuts for this session. Run `swirld.exe` from the installation
directory to start listening without showing the wheel.

See [global shortcuts](../README.md#global-shortcuts) to configure global
keys. For command-line use in PowerShell, run the executable in the installation
directory.

```powershell
$swirl = "$env:LOCALAPPDATA\Programs\Swirl\swirl.exe"
& $swirl show
& $swirl status
& $swirl cancel current
& $swirl quit
```

Keep `swirl_gui.dll` beside both `swirld.exe` and `swirl-editor.exe`.
To check rendering, launch both processes with `SWIRL_RENDERER=auto` and
inspect their standard error after displaying a menu. Use `cpu` to force
software rendering. The diagnostic value `dx12` permits the Microsoft
software adapter in a VM. Check menu transparency, dismissal, reopening and
editor resizing in each mode. A software adapter cannot measure physical
GPU performance.

Before upgrading or uninstalling, close the editor and run the final command above.
Run the new installer to upgrade in place. **Settings → Apps → Installed apps**
removes the program, its shortcuts and its startup entry. By default your
menus and settings remain in place. Checking **Also permanently delete all
Swirl app data** removes all menus, themes, shortcuts and
settings in the two `ing.ovenl.swirl` AppData folders. Files saved elsewhere
are kept. Upgrades and silent uninstalls keep your data.

### Build and verify the installer

On Linux, install a stable rustup toolchain with the
`x86_64-pc-windows-gnu` target, then run from the repository root.

```sh
devenv --profile windows shell -- windows-installer
```

Alternatively, install the MinGW, Python 3.11+ and NSIS dependencies listed
in the [Windows build job](../.github/workflows/release.yml) and run
`bash packaging/windows/build.sh`. The installer is written to
`$CARGO_TARGET_DIR/windows` or `target/windows` by default.

GitHub Actions checks executable architecture, console and GUI subsystems
and DLL import names. Assembly verifies the installer checksum.

The manual PowerShell test covers installation, menu launch, cancellation,
startup, shutdown, upgrade and removal. The test also verifies that a user edit survives
reinstallation and removal. To run the test from the source checkout in a
disposable Windows account, pass the version shown in the installer filename.

```powershell
$version = '0.1.1'
.\packaging\windows\check-installer.ps1 -Version $version -Installer ".\Swirl-$version-x64-setup.exe"
```

## Use the native package

The DEB and RPM install a systemd user service that starts at the next
graphical login when the desktop activates `graphical-session.target` and
imports `DISPLAY` on X11 or `WAYLAND_DISPLAY` on Wayland. To start it in the current graphical session, run
`systemctl --user daemon-reload` and `systemctl --user start ing.ovenl.swirl.service`.
Run `swirl show` to open the menu or `swirl-editor` to edit it. The first
service start creates an Open Home menu only if no configuration exists.

The native package includes the GNOME-enabled daemon and the companion
extension. On GNOME Shell 50, sign out and back in after installation, then
run `gnome-extensions enable ing.ovenl.swirl`. The extension supports Shell 50
only. The stock GNOME session on [Debian 13](https://packages.debian.org/trixie/gnome-shell)
uses Shell 48. Use a supported Wayland compositor there.

## Install with Nix

The flake exposes a standalone package for NixOS and other systems running Nix.
For a managed installation, import `inputs.swirl.nixosModules.default` in
NixOS or `inputs.swirl.homeManagerModules.default` in Home Manager and set
`services.swirl.enable = true;`. Both modules also have a `swirl` alias.
See [NixOS and Home Manager](../README.md#nixos-and-home-manager) for
managed menus, optional GNOME support and per-user settings.

For a standalone user profile, run the following command.

```sh
nix profile add github:Ovenling/Swirl/v0.1.1#swirl
```

The default Nix package installs the user service with a graphical-session
dependency. For GNOME Shell 50, install both `#swirl-gnome` and
`#gnome-shell-extension-swirl` in place of `#swirl`, then enable the extension.
Home Manager users can select these with `services.swirl.gnome.enable`.

The modules install the package automatically. For a package-only setup,
add the release flake as an input and use
`inputs.swirl.packages.${pkgs.stdenv.hostPlatform.system}.swirl` in
`environment.systemPackages` or `home.packages`. Commit your configuration's
`flake.lock` to record the exact revision and locked dependencies.

See [Install on NixOS](../README.md#install-on-nixos) for the flake input, installation steps and optional Ovenling Cachix configuration.

## Build and publish

1. Enable **Immutable releases** in the repository's GitHub settings.
   Restrict `v*` tags to trusted maintainers with a tag ruleset where available.
   The workflow uses the built-in `GITHUB_TOKEN` and checks immutability
   after publication.
2. Set the project and package versions consistently. Push a `vMAJOR.MINOR.PATCH`
   tag from a release-ready commit. The workflow verifies the tag and all draft
   assets before publication. GitHub then locks the tag and assets and creates
   a release attestation. Publish any fixes under a new version.
3. Cachix is optional. Set the Actions variable `CACHIX_CACHE` to the cache
   name to use it before the Nix flake check and build. For a private cache,
   set the Actions secret `CACHIX_READ_TOKEN` to a read-only token. Set
   `CACHIX_AUTH_TOKEN` to a write token to upload and pin the Nix
   outputs after the tag build. Cache failures do not block the release.

The Windows job passes its SHA-256 digest separately from the file.
Assembly checks the installer, native packages and Nix outputs against the pinned
commit and version, then adds the SPDX inventory, manifest
and `SHA256SUMS`. Only the publish job has `contents: write`. It checks
the checksum list against the digest from assembly, verifies the exact
file set and checks every uploaded digest before publishing. It uses
`attestations: read` to verify the published release with `gh release verify`.

The publisher retries draft lookup and attestation verification if GitHub
needs time to show them. Each check allows up to two minutes of backoff.
It never retries release creation, uploads or publication automatically.

If an upload stops, rerun the failed publish job from the same run to reuse
the original files. The publisher fills in missing assets on a matching
draft. It refuses conflicting assets, prereleases, changed tags and already
published releases. If a final check fails after publication, verify the
existing release before preparing a new version.

## Third-party notices

After updating dependencies, refresh the Linux notices from the locked sources.
The release workflow checks this file. Windows setup generates its own notices.

```sh
cargo fetch --locked
python3 packaging/notices.py --linux packaging/THIRD-PARTY-NOTICES.txt
```

The GNOME Shell extension includes the MIT grant for Ovenling's code.
GNOME Shell retains its own GPL terms. See the
[GNOME extension license guidelines](https://gjs.guide/extensions/review-guidelines/review-guidelines.html).
