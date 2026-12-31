#!/usr/bin/env bash
set -euo pipefail
usr=${1:?staging directory required}/usr
helpers=$usr/libexec/swirl
id=ing.ovenl.swirl
unit=$usr/lib/systemd/user
inter=${SWIRL_FONT:-$(find /usr/share/fonts -name InterVariable.ttf -print -quit)}
test -f "$inter"
install -Dm755 target/release/libswirl_gui.so "$helpers/libswirl_gui.so"
for exe in swirl swirld swirl-editor; do
    install -Dm755 "target/release/$exe" "$helpers/$exe"
    install -Dm755 packaging/native-launcher "$usr/bin/$exe"
    sed -i "s|@INTER@|$inter|" "$usr/bin/$exe"
done
install -m755 packaging/seed-starter-menu.sh "$helpers/"
install -m644 data/menus/open-home.toml.in "$helpers/"
install -Dm644 "packaging/systemd/$id.service" "$unit/$id.service"
sed -i -e 's|%h/.local/bin/|/usr/bin/|g' \
    -e '/^Type=exec$/a ExecStartPre=/usr/libexec/swirl/seed-starter-menu.sh' "$unit/$id.service"
install -d "$unit/graphical-session.target.wants"
ln -s "../$id.service" "$unit/graphical-session.target.wants/$id.service"

install -Dm644 packaging/desktop/*.desktop -t "$usr/share/applications"
desktop-file-validate "$usr/share/applications/"*.desktop
for size in 16 24 32 48 64 128 256 512; do
    icon="icons/hicolor/${size}x$size/apps/$id.png"
    install -Dm644 "assets/$icon" "$usr/share/$icon"
done
install -Dm644 gnome/extension/{metadata.json,*.js} -t "$usr/share/gnome-shell/extensions/$id"
install -Dm644 LICENSE -t "$usr/share/licenses/swirl"
install -Dm644 packaging/THIRD-PARTY-NOTICES.txt "$usr/share/licenses/swirl/THIRD-PARTY-NOTICES.txt"
install -m644 assets/twemoji/NOTICE.txt "$usr/share/licenses/swirl/Twemoji-NOTICE.txt"
install -Dm644 cargo-sources/ovenling-hotkeys-*/LICENSE "$usr/share/licenses/swirl/ovenling-hotkeys-LICENSE"
install -Dm644 cargo-sources/ovenling-hotkeys-*/protocols/xx-hotkey-v1.xml "$usr/share/licenses/swirl/xx-hotkey-v1.xml"
install -m644 assets/twemoji/LICENSE-GRAPHICS "$usr/share/licenses/swirl/Twemoji-LICENSE-GRAPHICS"
install -m644 assets/fonts/inter/LICENSE.txt "$usr/share/licenses/swirl/Inter-LICENSE"
install -m644 assets/fonts/lucide/LICENSE "$usr/share/licenses/swirl/Lucide-LICENSE"
install -m644 vendor/egui-winit/LICENSE-MIT "$usr/share/licenses/swirl/egui-winit-LICENSE-MIT"
install -m644 vendor/egui-winit/LICENSE-APACHE "$usr/share/licenses/swirl/egui-winit-LICENSE-APACHE"
examples=$usr/share/doc/swirl/examples
install -Dm644 data/hyprland/{swirl.lua,swirl.conf,layer-rules.lua} -t "$examples/hyprland"
install -Dm644 data/mangowc/swirl.conf -t "$examples/mangowc"
install -Dm644 data/menus/main.toml -t "$examples/menus"
install -m644 examples/config.example.toml "$examples/config.toml"
