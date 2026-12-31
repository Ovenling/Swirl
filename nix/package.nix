{
  appRevision ? "Local build",
  lib,
  craneLib,
  desktop-file-utils,
  fontconfig,
  glib,
  gtk3,
  inter,
  curl,
  coreutils,
  dbus,
  gnused,
  cacert,
  makeWrapper,
  libxkbcommon,
  libx11,
  libxcb,
  libxcursor,
  libxi,
  libxrandr,
  libxrender,
  libxfixes,
  libGL,
  wayland,
  udev,
  util-linux,
  pipewire,
  pkg-config,
  python3,
  runtimeShell,
  wireplumber,
  wl-clipboard,
  writeShellScript,
  writeShellScriptBin,
  withGnome ? false,
  enableSessionAutostart ? true,
}:

let
  seedStarterMenu = writeShellScript "swirl-seed-starter-menu" ''
    export PATH=${
      lib.makeBinPath [
        coreutils
        gnused
      ]
    }
    exec ${runtimeShell} ${../packaging/seed-starter-menu.sh} ${../data/menus/open-home.toml.in}
  '';
  # The Nix sandbox has no /etc/dbus-1/session.conf. Point the GNOME
  # tests' private session buses at the configuration shipped with D-Bus.
  testDbus = writeShellScriptBin "dbus-daemon" ''
    if [ "$1" = --session ]; then
      shift
      set -- --config-file=${dbus}/share/dbus-1/session.conf "$@"
    fi
    exec ${dbus}/bin/dbus-daemon "$@"
  '';
  commonArgs = {
    cargoVendorDir = craneLib.vendorCargoDeps {
      cargoLock = ../Cargo.lock;
      outputHashes = {
        "git+https://github.com/Ovenling/ovenling-crossplatform?rev=1ccfcadf7a7da1317c8a8bf109ac231cf66e011c#1ccfcadf7a7da1317c8a8bf109ac231cf66e011c" =
          "sha256-YiF5bthinMS3JfK9g20PgO2c+CmsXZZglKb2+mGg5SU=";
        "git+https://github.com/Ovenling/ovenling-hotkeys?rev=b6ff4d7caf80a61c8f5fcc870fb89a9bf6d83372#b6ff4d7caf80a61c8f5fcc870fb89a9bf6d83372" =
          "sha256-XqGus5LK+OjI97H4B7xz0lR85F2cM6CTsrgd9oJ6+MA=";
        "git+https://github.com/Ovenling/ovenling-ui?rev=2306c9b9c40fcc01250957ca27e998cb21bf7473#2306c9b9c40fcc01250957ca27e998cb21bf7473" =
          "sha256-7pMTu7QgDqytSXZW42qZS3yO9aRPcrQ9jozoZPfFd7k=";
      };
    };
    pname = if withGnome then "swirl-gnome" else "swirl";
    version = (builtins.fromTOML (builtins.readFile ../Cargo.toml)).workspace.package.version;
    src = lib.fileset.toSource {
      root = ../.;
      fileset = lib.fileset.unions [
        ../Cargo.lock
        ../Cargo.toml
        ../crates
        ../vendor
        ../assets
        ../data
        ../examples
        ../packaging/desktop
        ../packaging/windows/resources.rs
        ../packaging/seed-starter-menu.sh
        ../scripts
        (lib.fileset.difference ../tests ../tests/gnome)
      ];
    };
    strictDeps = true;
    cargoExtraArgs =
      "--workspace --locked" + lib.optionalString withGnome " --features swirl-daemon/gnome";
    cargoTestCommand = "cargo test";
    cargoTestExtraArgs = "--all-targets";
    nativeBuildInputs = [ pkg-config ];
    buildInputs = [
      libxkbcommon
      udev
    ];
  };
  cargoArtifacts = craneLib.buildDepsOnly (
    commonArgs
    // {
      cargoTestExtraArgs = commonArgs.cargoTestExtraArgs + " --no-run";

      # The registry eframe crate depends on the real local egui-winit adapter.
      # Keep that adapter available while Crane stubs the application crates.
      extraDummyScript = ''
        cp -r --remove-destination ${../vendor/egui-winit}/src/. "$out/vendor/egui-winit/src/"
      '';
    }
  );
in
craneLib.buildPackage (
  commonArgs
  // {
    OVENLING_REVISION = appRevision;
    inherit cargoArtifacts;

    nativeBuildInputs = [
      desktop-file-utils
      makeWrapper
      pkg-config
    ];
    buildInputs = [
      libxkbcommon
      udev
    ];
    nativeCheckInputs = [
      python3
      util-linux # prlimit for the process-isolation fixture test
    ]
    ++ lib.optional withGnome testDbus;
    nativeInstallCheckInputs = [ python3 ];
    doInstallCheck = true;

    postInstallCheck = ''
      test -x "$out/bin/swirl"
      test -s "$out/lib/libswirl_gui.so"
      "$out/bin/swirl-editor" --help
      test -s "$out/share/licenses/swirl/Inter-LICENSE"
      test -s "$out/share/licenses/swirl/Twemoji-NOTICE.txt"
      test -s "$out/share/licenses/swirl/Twemoji-LICENSE-GRAPHICS"
      test -r "$out/share/systemd/user/ing.ovenl.swirl.service"
      python3 ${../packaging/check-packaged-wayland.py} "$out/bin/swirld"
    ''
    + lib.optionalString enableSessionAutostart ''
      service_dir="$out/share/systemd/user"
      test "$service_dir/graphical-session.target.wants/ing.ovenl.swirl.service" -ef "$service_dir/ing.ovenl.swirl.service"
    '';

    # Exercise the real shaping path during cargo tests as well as at runtime.
    SWIRL_CURL = "${curl}/bin/curl";
    SWIRL_FONT = "${inter}/share/fonts/truetype/InterVariable.ttf";

    preCheck = ''
      # Protocol tests dlopen Wayland before the installed wrappers exist.
      export LD_LIBRARY_PATH="${lib.makeLibraryPath [ wayland ]}''${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
    '';

    postCheck = ''
      python3 -B -m unittest discover -s tests/latency -p 'test_*.py'
      python3 -B -m unittest discover -s tests/compositors -p 'test_*.py'
    '';

    postInstall = ''
      desktop_file="$out/share/applications/ing.ovenl.swirl.desktop"
      install -Dm644 \
        packaging/desktop/ing.ovenl.swirl.desktop \
        "$desktop_file"
      substituteInPlace "$desktop_file" \
        --replace-fail 'Exec=swirld' "Exec=$out/bin/swirld"
      desktop-file-validate "$desktop_file"

      editor_desktop="$out/share/applications/ing.ovenl.swirl.editor.desktop"
      install -Dm644 packaging/desktop/ing.ovenl.swirl.editor.desktop "$editor_desktop"
      substituteInPlace "$editor_desktop" \
        --replace-fail 'Exec=swirl-editor' "Exec=$out/bin/swirl-editor"
      desktop-file-validate "$editor_desktop"

      service_dir="$out/share/systemd/user"
      service="$service_dir/ing.ovenl.swirl.service"
      install -Dm644 ${../packaging/systemd/ing.ovenl.swirl.service} "$service"
      substituteInPlace "$service" \
        --replace-fail '%h/.local/bin/' "$out/bin/" \
        --replace-fail '/bin/sh -c' '${runtimeShell} -c' \
        --replace-fail 'sleep 0.1' '${coreutils}/bin/sleep 0.1' \
        --replace-fail 'Type=exec' $'Type=exec\nExecStartPre=${seedStarterMenu}'
      ${lib.optionalString enableSessionAutostart ''
        mkdir -p "$service_dir/graphical-session.target.wants"
        ln -s ../ing.ovenl.swirl.service "$service_dir/graphical-session.target.wants/ing.ovenl.swirl.service"
      ''}

      for size in 16 24 32 48 64 128 256 512; do
        install -Dm644 \
          assets/icons/hicolor/''${size}x''${size}/apps/ing.ovenl.swirl.png \
          "$out/share/icons/hicolor/''${size}x''${size}/apps/ing.ovenl.swirl.png"
      done

      install -Dm644 ${../LICENSE} "$out/share/licenses/swirl/LICENSE"
      install -Dm644 ${../packaging/THIRD-PARTY-NOTICES.txt} $out/share/licenses/swirl/THIRD-PARTY-NOTICES.txt
      install -Dm644 ${commonArgs.cargoVendorDir}/*/ovenling-hotkeys-*/LICENSE "$out/share/licenses/swirl/ovenling-hotkeys-LICENSE"
      install -Dm644 ${commonArgs.cargoVendorDir}/*/ovenling-hotkeys-*/protocols/xx-hotkey-v1.xml "$out/share/licenses/swirl/xx-hotkey-v1.xml"
      install -Dm644 assets/fonts/inter/LICENSE.txt "$out/share/licenses/swirl/Inter-LICENSE"
      install -Dm644 assets/twemoji/NOTICE.txt "$out/share/licenses/swirl/Twemoji-NOTICE.txt"
      install -Dm644 assets/twemoji/LICENSE-GRAPHICS "$out/share/licenses/swirl/Twemoji-LICENSE-GRAPHICS"
      install -Dm644 assets/fonts/lucide/LICENSE "$out/share/licenses/swirl/Lucide-LICENSE"

      install -Dm644 data/hyprland/swirl.lua \
        "$out/share/doc/swirl/examples/hyprland/swirl.lua"
      install -Dm644 data/hyprland/swirl.conf \
        "$out/share/doc/swirl/examples/hyprland/swirl.conf"
      install -Dm644 data/hyprland/layer-rules.lua \
        "$out/share/doc/swirl/examples/hyprland/layer-rules.lua"
      install -Dm644 data/mangowc/swirl.conf \
        "$out/share/doc/swirl/examples/mangowc/swirl.conf"
      install -Dm644 examples/config.example.toml \
        "$out/share/doc/swirl/examples/config.toml"
      install -Dm644 data/menus/main.toml \
        "$out/share/doc/swirl/examples/menus/main.toml"
    '';

    postFixup = ''
      wrapProgram "$out/bin/swirl" \
        --set-default SWIRL_SEED_STARTER_MENU "${seedStarterMenu}"

      wrapProgram "$out/bin/swirl-editor" \
        --suffix PATH : "${lib.makeBinPath [ fontconfig ]}" \
        --prefix LD_LIBRARY_PATH : "${
          lib.makeLibraryPath [
            libGL
            wayland
            libxkbcommon
            libx11
            libxcb
            libxcursor
            libxi
            libxrandr
            libxrender
            libxfixes
          ]
        }" \
        --set-default SWIRL_FONT "${inter}/share/fonts/truetype/InterVariable.ttf" \
        --set-default SWIRL_CURL "${curl}/bin/curl" \
        --set-default CURL_CA_BUNDLE "${cacert}/etc/ssl/certs/ca-bundle.crt"

      wrapProgram "$out/bin/swirld" \
        --prefix LD_LIBRARY_PATH : "${lib.makeLibraryPath [ wayland ]}" \
        --set-default SWIRL_WL_COPY "${wl-clipboard}/bin/wl-copy" \
        --set-default SWIRL_CURL "${curl}/bin/curl" \
        --set-default CURL_CA_BUNDLE "${cacert}/etc/ssl/certs/ca-bundle.crt" \
        --set-default SWIRL_FONT \
        "${inter}/share/fonts/truetype/InterVariable.ttf" \
        --set-default SWIRL_GTK_LAUNCH \
        "${gtk3}/bin/gtk-launch" \
        --set-default SWIRL_GIO \
        "${glib.bin}/bin/gio" \
        --set-default SWIRL_WPCTL \
        "${wireplumber}/bin/wpctl" \
        --set-default SWIRL_PW_DUMP \
        "${pipewire}/bin/pw-dump"
    '';

    passthru = { inherit withGnome enableSessionAutostart; };

    meta = {
      description = "Radial command menu for X11 and Wayland";
      mainProgram = "swirld";
      license = with lib.licenses; [
        mit
        ofl
        cc-by-40
      ];
      platforms = lib.platforms.linux;
    };
  }
)
