#!/usr/bin/env bash
set -euo pipefail
cmp packaging/THIRD-PARTY-NOTICES.txt /usr/share/licenses/swirl/THIRD-PARTY-NOTICES.txt
unit=/usr/lib/systemd/user/ing.ovenl.swirl.service
test -f "$unit"
test "$unit" -ef /usr/lib/systemd/user/graphical-session.target.wants/ing.ovenl.swirl.service
grep -Fx 'ExecStart=/usr/bin/swirld' "$unit"
grep -Fx 'ExecStartPre=/usr/libexec/swirl/seed-starter-menu.sh' "$unit"
if grep -F '%h/.local' "$unit"; then exit 1; fi
test -s /usr/libexec/swirl/libswirl_gui.so
swirl-editor --help
for exe in swirl swirld swirl-editor; do
    test -x "/usr/bin/$exe"
    test -x "/usr/libexec/swirl/$exe"
    libraries=$(ldd "/usr/libexec/swirl/$exe")
    if grep -F 'not found' <<< "$libraries"; then exit 1; fi
done
desktop-file-validate /usr/share/applications/ing.ovenl.swirl*.desktop
test -s /usr/share/gnome-shell/extensions/ing.ovenl.swirl/extension.js
grep -Fq 'Twemoji' /usr/share/licenses/swirl/Twemoji-NOTICE.txt
grep -Fq 'Creative Commons' /usr/share/licenses/swirl/Twemoji-LICENSE-GRAPHICS
test -s /usr/share/licenses/swirl/Inter-LICENSE
command -v fc-match >/dev/null
test -s "$(find /usr/share/fonts -name InterVariable.ttf -print -quit)"
XDG_CONFIG_HOME=$(mktemp -d)
export XDG_CONFIG_HOME
/usr/libexec/swirl/seed-starter-menu.sh
menu=$XDG_CONFIG_HOME/ing.ovenl.swirl/menus/main.toml
grep -Fx "target = \"$HOME\"" "$menu"
echo '# preserved' >> "$menu"
/usr/libexec/swirl/seed-starter-menu.sh
grep -Fx '# preserved' "$menu"
python3 packaging/check-packaged-wayland.py /usr/bin/swirld
