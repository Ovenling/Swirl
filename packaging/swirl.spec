%global debug_package %{nil}
# Avoid generating full Rust debug data that would be stripped from the RPM.
%global rustflags_debuginfo 0
%global cargo_release_env CARGO_PROFILE_RELEASE_LTO=thin CARGO_PROFILE_RELEASE_CODEGEN_UNITS=1
Name:           swirl
Version:        %{upstream_version}
Release:        1%{?dist}
Summary:        Radial command menus and editor for X11 and Wayland
# MIT covers the application. The package also ships dependency code and assets.
License:        MIT AND Apache-2.0 AND BSD-2-Clause AND BSD-3-Clause AND ISC AND Unicode-3.0 AND Zlib AND CC-BY-4.0 AND CC0-1.0 AND MPL-2.0 AND OFL-1.1
URL:            https://ovenl.ing/swirl/
Source0:        %{name}-%{version}.tar.gz
ExclusiveArch:  x86_64
BuildRequires:  gcc, pkgconf-pkg-config, desktop-file-utils, rsms-inter-vf-fonts
BuildRequires:  wayland-devel, libxkbcommon-devel, systemd-devel
Requires:       systemd, libwayland-client, libwayland-egl, libxkbcommon, libglvnd-glx, libglvnd-egl
Requires:       libX11 libX11-xcb libxcb libxkbcommon-x11 libXcursor libXi libXrandr libXrender libXfixes
Requires:       fontconfig, rsms-inter-vf-fonts, wl-clipboard, /usr/bin/curl, ca-certificates
Recommends:     gtk3, glib2, wireplumber, pipewire-utils

%description
Show radial menus from shortcuts, navigate with a pointer or keyboard
and edit menus visually. Includes the optional GNOME Shell extension.

%prep
%setup -q

%build
%{cargo_release_env} cargo build --frozen --release --workspace --features swirl-daemon/gnome

%install
bash packaging/install-native.sh "%{buildroot}"

%check
%{cargo_release_env} cargo test --frozen --release -p swirl-cli

%files
/usr/bin/swirl
/usr/bin/swirld
/usr/bin/swirl-editor
/usr/libexec/swirl
/usr/lib/systemd/user/ing.ovenl.swirl.service
/usr/lib/systemd/user/graphical-session.target.wants/ing.ovenl.swirl.service
/usr/share/applications/ing.ovenl.swirl*.desktop
/usr/share/icons/hicolor/*/apps/ing.ovenl.swirl.png
/usr/share/gnome-shell/extensions/ing.ovenl.swirl
%doc /usr/share/doc/swirl
%license /usr/share/licenses/swirl
