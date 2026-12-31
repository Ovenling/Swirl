#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/../.."
results=$(mktemp -d)
trap 'rm -rf "$results"' EXIT
nix eval --impure --json --expr 'import ./tests/compositors/integrations.nix { }' > "$results/evaluation.json"
python3 - "$results" <<'PYTHON'
import configparser
import json
from pathlib import Path
import re
import sys

root = Path(sys.argv[1])
result = json.loads((root / "evaluation.json").read_text())
assert all(result["checks"].values()), result["checks"]
for key, filename in {
    "lua": "hyprland.lua",
    "luaWithBinding": "hyprland-binding.lua",
    "mangoConfig": "mango.conf",
    "mangoStartup": "mango-autostart.sh",
}.items():
    (root / filename).write_text(result[key])

rules = [line for line in result["mangoConfig"].splitlines() if line.startswith("layerrule=")]
assert len(rules) == 2, rules
expected = {"^swirl$", "^swirl-blocker$"}
for rule in rules:
    fields = dict(part.split(":", 1) for part in rule.removeprefix("layerrule=").split(","))
    namespace = fields.pop("layer_name")
    assert namespace in expected, namespace
    expected.remove(namespace)
    assert fields == {"noanim": "1", "noblur": "1", "noshadow": "1"}, fields
    for unrelated in ["swirl-editor", "swirl-pointer-probe", "swirl-blocker-extra", "pantry", "waybar"]:
        assert re.search(namespace, unrelated) is None, (namespace, unrelated)
assert not expected
assert "animations=1" in result["mangoConfig"]
assert "layer_animations=1" in result["mangoConfig"]

wayfire = configparser.ConfigParser(interpolation=None)
wayfire.read_string(result["wayfireConfig"])
plugins = wayfire["core"]["plugins"].split()
assert plugins[0] == "foreign-toplevel", plugins
assert plugins.count("foreign-toplevel") == 1, plugins
assert {"place", "command"} <= set(plugins), plugins
assert not {"ipc", "ipc-rules", "wm-actions"} & set(plugins), plugins
assert wayfire["command"]["command_terminal"] == "foot"
print(f"{len(result['checks'])} Home Manager integration checks passed.")
PYTHON

for variant in plain binding; do
  if [ "$variant" = plain ]; then
    config="$results/hyprland.lua"
    bindings=0
  else
    config="$results/hyprland-binding.lua"
    bindings=1
  fi
  luac -p "$config"
  lua - "$config" "$bindings" <<'LUA'
local rules, bindings = {}, {}
hl = {
    layer_rule = function(rule) table.insert(rules, rule) end,
    -- Register Home Manager's startup/shutdown callbacks without running them.
    on = function() end,
    dsp = { global = function(shortcut) return shortcut end },
    bind = function(chord, shortcut, options)
        table.insert(bindings, {chord, shortcut, options})
    end,
}
dofile(arg[1])
assert(swirl_user_config == true, "existing user config must execute")
assert(#rules == 2, "expected exactly two Swirl layer rules")
local expected = { ["^swirl$"] = true, ["^swirl-blocker$"] = true }
local names = {}
for _, rule in ipairs(rules) do
    assert(expected[rule.match.namespace], "unexpected or duplicate namespace")
    expected[rule.match.namespace] = nil
    assert(rule.no_anim == true, "compositor layer animation must be disabled")
    for key in pairs(rule) do
        assert(key == "name" or key == "match" or key == "no_anim", "unexpected effect")
    end
    for key in pairs(rule.match) do assert(key == "namespace", "unexpected match") end
    assert(type(rule.name) == "string" and not names[rule.name], "unique rule name required")
    names[rule.name] = true
end
assert(#bindings == tonumber(arg[2]), "shortcut opt-in must remain independent")
if #bindings == 1 then
    assert(bindings[1][1] == "SUPER + SPACE")
    assert(bindings[1][2] == "ing.ovenl.swirl:main")
    assert(bindings[1][3].dont_inhibit == true)
end
LUA
done
bash -n "$results/mango-autostart.sh"
# Use the compositor package's own libraries rather than the app toolchain pin.
if ! env -u LD_LIBRARY_PATH mango -c "$results/mango.conf" -p > "$results/mango-parse.log" 2>&1; then
  cat "$results/mango-parse.log"
  exit 1
fi
printf 'Generated Hyprland Lua, Wayfire config, Mango rules, and startup script checks passed.\n'
