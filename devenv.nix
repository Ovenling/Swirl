{ pkgs, inputs, ... }:
let
  # Keep the app toolchain and existing desktop fixtures on the packaging pin.
  # Only optional compositor fixtures use the same newer pin as Rolling Pin.
  nativePkgs = import inputs.native-compositors {
    system = pkgs.stdenv.hostPlatform.system;
  };
in
{
  packages = with pkgs; [
    cargo
    clippy
    dbus
    nixfmt
    udev
    util-linux # prlimit for the process-isolation fixture test
    libxkbcommon
    pkg-config
    python3
    pipewire
    rustc
    rustfmt
    wireplumber
  ];

  env = {
    LD_LIBRARY_PATH = pkgs.lib.makeLibraryPath [
      pkgs.libGL
      pkgs.wayland
      pkgs.libxkbcommon
      pkgs.libx11
      pkgs.libxcb
      pkgs.libxcursor
      pkgs.libxi
      pkgs.libxrandr
      pkgs.libxrender
      pkgs.libxfixes
      pkgs.vulkan-loader
    ];
    SWIRL_WL_COPY = "${pkgs.wl-clipboard}/bin/wl-copy";
    SWIRL_CURL = "${pkgs.curl}/bin/curl";
    CURL_CA_BUNDLE = "${pkgs.cacert}/etc/ssl/certs/ca-bundle.crt";
    SWIRL_FONT = "${pkgs.inter}/share/fonts/truetype/InterVariable.ttf";
    SWIRL_GIO = "${pkgs.glib.bin}/bin/gio";
    SWIRL_GTK_LAUNCH = "${pkgs.gtk3}/bin/gtk-launch";
    SWIRL_WPCTL = "${pkgs.wireplumber}/bin/wpctl";
    SWIRL_PW_DUMP = "${pkgs.pipewire}/bin/pw-dump";
  };

  scripts.dev-fmt.exec = ''
    set -euo pipefail
    cargo fmt --all
    nixfmt devenv.nix flake.nix nix/*.nix tests/compositors/*.nix
  '';
  scripts.dev-lint.exec = ''
    set -euo pipefail
    cargo fmt --all --check
    nixfmt --check devenv.nix flake.nix nix/*.nix tests/compositors/*.nix
    cargo clippy --workspace --all-targets --locked -- -D warnings
  '';
  scripts.dev-test.exec = ''
    set -euo pipefail
    cargo test --workspace --all-targets --locked
    python3 -B -m unittest discover -s tests/latency -p 'test_*.py'
    python3 -B -m unittest discover -s tests/compositors -p 'test_*.py'
  '';
  scripts.dev-check.exec = ''
    set -euo pipefail
    dev-lint
    dev-test
  '';

  # Environment qualification is explicit and never compiles or launches the app.
  enterTest = ''
    set -euo pipefail
    cargo --version
    rustc --version
    rustfmt --version
    cargo clippy --version
    nixfmt --version
    python3 --version
    pkg-config --modversion libudev xkbcommon libpipewire-0.3 wireplumber-0.5
    for executable in "$SWIRL_WL_COPY" "$SWIRL_CURL" "$SWIRL_GIO" "$SWIRL_GTK_LAUNCH" "$SWIRL_WPCTL" "$SWIRL_PW_DUMP"; do
      test -x "$executable"
    done
    for resource in "$SWIRL_FONT" "$CURL_CA_BUNDLE"; do
      test -r "$resource"
    done
    test -n "$LD_LIBRARY_PATH"
  '';

  profiles.windows.module = {
    packages = with pkgs; [
      nsis
      perl
    ];
    scripts.windows-cargo.exec = ''
      set -euo pipefail
      toolchain=$(${pkgs.rustup}/bin/rustup which --toolchain stable rustc)
      export PATH="$(dirname "$toolchain"):${pkgs.pkgsCross.mingwW64.stdenv.cc}/bin:$PATH"
      export NIX_LDFLAGS_x86_64_w64_mingw32="-L${pkgs.pkgsCross.mingwW64.windows.pthreads}/lib"
      export CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER=x86_64-w64-mingw32-gcc
      export CARGO_TARGET_X86_64_PC_WINDOWS_GNU_RUSTFLAGS="-C link-arg=-static"
      export CC_x86_64_pc_windows_gnu=x86_64-w64-mingw32-gcc
      export AR_x86_64_pc_windows_gnu=x86_64-w64-mingw32-ar
      export RANLIB_x86_64_pc_windows_gnu=x86_64-w64-mingw32-ranlib
      if [[ "$1" == windows-installer ]]; then
        exec bash packaging/windows/build.sh
      fi
      exec cargo "$@"
    '';
    scripts.windows-installer.exec = "windows-cargo windows-installer";
  };

  profiles.module-tests.module = {
    packages = [
      pkgs.lua
      nativePkgs.mango
    ];
    scripts.dev-test-integrations.exec = "bash tests/compositors/check-integrations.sh";
  };

  profiles.native-tests.module = {
    packages = with pkgs; [
      xorg-server
      xauth
      xdotool
      xrandr
      sway-unwrapped
      swaybg
      niri
      nativePkgs.mango
      nativePkgs.labwc
      nativePkgs.wayfire
      kdePackages.kwin
      kdePackages.plasma-workspace
      kdePackages.plasma-desktop
      kdePackages.kactivitymanagerd
      kdePackages.qtbase
      gnome-shell
      mutter
      bubblewrap
      gjs
      dbus
      glib.bin
      grim
      wayland
      wayland-scanner
      wayland-utils
      stdenv.cc
      libei
      (python3.withPackages (p: [
        p.pillow
        p.dbus-next
      ]))
    ];
    env.SWIRL_TEST_MESA = "${pkgs.mesa}";
    env.SWIRL_TEST_NATIVE_MESA = "${nativePkgs.mesa}";
    # MangoWC needs DMA-BUFs. Its private VM uses a virtual GPU backed by
    # software rendering, without exposing or changing host GPU devices.
    env.SWIRL_TEST_VM_QEMU = "${nativePkgs.qemu}/bin/qemu-system-x86_64";
    env.SWIRL_TEST_VM_KERNEL = "${nativePkgs.linuxPackages.kernel}";
    env.SWIRL_TEST_VM_MODULES = "${nativePkgs.linuxPackages.kernel.modules}";
    env.SWIRL_TEST_VM_KERNEL_VERSION = nativePkgs.linuxPackages.kernel.modDirVersion;
    env.SWIRL_TEST_VM_SHELL = "${nativePkgs.pkgsStatic.busybox}/bin/sh";
    env.SWIRL_TEST_VM_MOUNT = "${nativePkgs.util-linux}/bin/mount";
    env.SWIRL_TEST_VM_INSMOD = "${nativePkgs.kmod}/bin/insmod";
    env.SWIRL_TEST_VM_MODPROBE = "${nativePkgs.kmod}/bin/modprobe";
    env.SWIRL_TEST_VM_PRLIMIT = "${nativePkgs.util-linux}/bin/prlimit";
    env.SWIRL_TEST_VM_SWAY = "${nativePkgs.sway-unwrapped}/bin/sway";
    env.SWIRL_TEST_PLASMA_DESKTOP = "${pkgs.kdePackages.plasma-desktop}";
    env.SWIRL_TEST_KACTIVITYMANAGERD = "${pkgs.kdePackages.kactivitymanagerd}/libexec/kactivitymanagerd";
    scripts.dev-test-compositors.exec = ''
      set -euo pipefail
      dev-native-env-check
      bash tests/compositors/build-input.sh
      python3 tests/compositors.py "$@"
    '';
    scripts.dev-native-env-check.exec = ''
      set -euo pipefail
      for tool in sway swaybg niri mango labwc wayfire kwin_wayland plasmashell gnome-shell mutter bwrap gjs dbus-daemon gdbus grim wayland-info wayland-scanner cc; do
        command -v "$tool" > /dev/null
      done
      test -f "$SWIRL_TEST_MESA/share/glvnd/egl_vendor.d/50_mesa.json"
      test -f "$SWIRL_TEST_NATIVE_MESA/share/glvnd/egl_vendor.d/50_mesa.json"
      test -f "$SWIRL_TEST_VM_KERNEL/bzImage"
      test -d "$SWIRL_TEST_VM_MODULES/lib/modules/$SWIRL_TEST_VM_KERNEL_VERSION"
      for tool in "$SWIRL_TEST_VM_QEMU" "$SWIRL_TEST_VM_SHELL" "$SWIRL_TEST_VM_MOUNT" "$SWIRL_TEST_VM_INSMOD" "$SWIRL_TEST_VM_MODPROBE" "$SWIRL_TEST_VM_PRLIMIT" "$SWIRL_TEST_VM_SWAY"; do
        test -x "$tool"
      done
      test -x "$SWIRL_TEST_KACTIVITYMANAGERD"
      pkg-config --modversion wayland-client xkbcommon
      python3 -c 'import PIL, dbus_next'
    '';
    enterTest = "dev-native-env-check";
  };
}
