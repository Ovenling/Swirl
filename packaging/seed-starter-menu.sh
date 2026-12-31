#!/bin/sh
set -eu

template=${1-"$(dirname -- "$0")/open-home.toml.in"}
config=${XDG_CONFIG_HOME:-"$HOME/.config"}/ing.ovenl.swirl
menus=$config/menus
for existing in "$config/config.toml" "$config/config.nix.toml" "$menus/"*.toml; do
    if [ -e "$existing" ] || [ -L "$existing" ]; then
        exit 0
    fi
done

# A managed system library is already usable. A starter menu would mask it.
dirs=${XDG_CONFIG_DIRS:-/etc/xdg}:
while [ -n "$dirs" ]; do
    dir=${dirs%%:*}
    dirs=${dirs#*:}
    case "$dir" in
        /*) [ ! -f "$dir/ing.ovenl.swirl/config.nix.toml" ] || exit 0 ;;
    esac
done

umask 077
mkdir -p -- "$menus"
staged=$(mktemp "$menus/.starter.XXXXXXXX")
trap 'rm -f -- "$staged"' EXIT
trap 'exit 1' HUP INT TERM
home_toml=$(printf '%s\n' "$HOME" | sed 's/[\\"]/\\&/g')
home_replacement=$(printf '%s\n' "$home_toml" | sed 's/[\\&|]/\\&/g')
sed "s|@home@|$home_replacement|" "$template" > "$staged"
# A concurrently created menu wins.
ln -T -- "$staged" "$menus/main.toml" 2>/dev/null || [ -e "$menus/main.toml" ]
