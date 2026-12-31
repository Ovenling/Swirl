"""Generate redistribution notices for the locked Linux or Windows build."""

import argparse
from collections import defaultdict
import json
from pathlib import Path
import subprocess


def runtime_packages(linux):
    target = "x86_64-unknown-linux-gnu" if linux else "x86_64-pc-windows-gnu"
    options = ["--features", "swirl-daemon/gnome"] if linux else []
    data = json.loads(subprocess.check_output([
        "cargo", "metadata", "--format-version=1", "--locked", "--offline",
        "--filter-platform", target, *options,
    ]))
    nodes = {node["id"]: node for node in data["resolve"]["nodes"]}
    packages = {p["id"]: p for p in data["packages"]}
    pending = list(data["workspace_members"])
    # mlua statically compiles Lua 5.4 from this build dependency on Linux.
    if linux:
        pending.extend(key for key in packages if packages[key]["name"] == "lua-src")
    seen = set()
    while pending:
        key = pending.pop()
        if key in seen:
            continue
        seen.add(key)
        package = packages[key]
        if package["source"] is not None or package["name"] == "egui-winit":
            yield package
        for dep in nodes[key]["deps"]:
            if any(k["kind"] is None for k in dep["dep_kinds"]):
                pending.append(dep["pkg"])


def notices(linux):
    packages = sorted(runtime_packages(linux), key=lambda p: (p["name"], p["version"]))
    roots = {p["name"]: Path(p["manifest_path"]).parent for p in packages}
    groups = defaultdict(set)
    for package in packages:
        name = package["name"]
        license_id = package["license"]
        root = Path(package["manifest_path"]).parent
        files = sorted(p for p in root.iterdir() if p.is_file() and
                       p.name.upper().startswith(("LICENSE", "LICENCE", "NOTICE", "COPYING", "COPYRIGHT")))
        if name in {"ovenling-tray", "ovenling-shortcut-editor"}:
            owner = "ovenling-ui" if name == "ovenling-tray" else "ovenling-hotkeys"
            files = [roots[owner] / "LICENSE"]
        if name == "self_cell" and license_id == "Apache-2.0 OR GPL-2.0-only":
            license_id = "Apache-2.0"
            files = [p for p in files if p.name != "LICENSE-GPLv2"]
        if name == "mlua-sys" and license_id == "MIT":
            files = [roots["mlua"] / "LICENSE"]
        if not files:
            # Some published crates omit the workspace license. Use the matching
            # sibling license or a verbatim copy of the declared standard terms.
            if name == "alloc-stdlib" and license_id == "BSD-3-Clause":
                files = [roots["alloc-no-stdlib"] / "LICENSE"]
            elif name == "clipboard-win" and license_id == "BSL-1.0":
                files = [roots["error-code"] / "LICENSE"]
            elif name == "hexf-parse" and license_id == "CC0-1.0":
                files = [Path(__file__).parent / "windows/CC0-1.0.txt"]
            elif name == "epaint_default_fonts":
                files = [roots["egui-winit"] / "LICENSE-APACHE"]
            elif license_id in {"Apache-2.0", "MIT OR Apache-2.0", "Apache-2.0/MIT", "Apache-2.0 OR MIT", "MIT/Apache-2.0"}:
                license_id = "Apache-2.0"
                files = [roots["egui-winit"] / "LICENSE-APACHE"]
            else:
                raise SystemExit(f"Missing dependency notice for {name}")
        for path in files:
            text = path.read_text(encoding="utf-8-sig").strip()
            if not text:
                raise SystemExit(f"Empty notice for {name}: {path.name}")
            label = f"{name} {package['version']} ({license_id})"
            if license_id == "MPL-2.0":
                label += f" — source: https://static.crates.io/crates/{name}/{name}-{package['version']}.crate"
            groups[text].add(label)
    twemoji = Path("assets/twemoji")
    attribution = (twemoji / "NOTICE.txt").read_text().strip()
    license_text = (twemoji / "LICENSE-GRAPHICS").read_text().strip()
    groups[attribution + "\n\n" + license_text].add("Twemoji graphics (CC-BY-4.0)")
    groups[Path("assets/fonts/inter/LICENSE.txt").read_text().strip()].add("Inter Regular and SemiBold")
    groups[Path("assets/fonts/lucide/LICENSE").read_text().strip()].add("Lucide icons")
    if linux:
        lua, = roots["lua-src"].glob("lua-5.4.*/lua.h")
        header = lua.read_text()
        start = header.index("* Copyright (C)")
        grant = header[start:header.index("*****", start)]
        groups["\n".join(line.removeprefix("*").strip() for line in grant.splitlines()).strip()].add(
            f"{lua.parent.name} (MIT)"
        )
    mappings = roots["gilrs"] / "SDL_GameControllerDB" / "LICENSE"
    groups[mappings.read_text().strip()].add("SDL GameControllerDB (gilrs)")
    fonts = roots["epaint_default_fonts"] / "fonts"
    for file, font in (
        ("OFL.txt", "Noto Emoji Regular"),
        ("emoji-icon-font-mit-license.txt", "Emoji Icon Font"),
    ):
        groups[(fonts / file).read_text().strip()].add(font)
    for text, projects in groups.items():
        yield "\n".join(sorted(projects)) + "\n\n" + text


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--linux", action="store_true", help="use Linux release features")
    parser.add_argument("output", type=Path)
    args = parser.parse_args()
    platform = "Linux" if args.linux else "Windows"
    header = f"Swirl for {platform} — third-party notices"
    text = "\n\n".join([header, *notices(args.linux)])
    text = "\n".join(line.rstrip() for line in text.splitlines())
    args.output.write_text(text + "\n", encoding="utf-8", newline="\n")
