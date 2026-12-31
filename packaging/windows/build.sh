#!/usr/bin/env bash
# Cross-compile and package the native x64 Windows menu, CLI, editor and launcher.
set -euo pipefail
cd "$(dirname -- "$0")/../.."
target=x86_64-pc-windows-gnu
CARGO_TARGET_DIR=$(realpath -m -- "${CARGO_TARGET_DIR:-target}")
export CARGO_TARGET_DIR
export CARGO_BUILD_JOBS=${CARGO_BUILD_JOBS:-6}
export CARGO_PROFILE_RELEASE_STRIP=symbols
# Fold duplicate code while retaining the normal release optimization level.
export CARGO_PROFILE_RELEASE_LTO=fat
export CARGO_PROFILE_RELEASE_CODEGEN_UNITS=1
export CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER=x86_64-w64-mingw32-gcc
# Avoid a dependency on a separate MinGW thread or GCC runtime installation.
export CARGO_TARGET_X86_64_PC_WINDOWS_GNU_RUSTFLAGS="${CARGO_TARGET_X86_64_PC_WINDOWS_GNU_RUSTFLAGS:--C link-arg=-static}"
export CC_x86_64_pc_windows_gnu=x86_64-w64-mingw32-gcc
export CXX_x86_64_pc_windows_gnu=x86_64-w64-mingw32-g++
export AR_x86_64_pc_windows_gnu=x86_64-w64-mingw32-ar
export RANLIB_x86_64_pc_windows_gnu=x86_64-w64-mingw32-ranlib
for tool in cargo rustc makensis python3 x86_64-w64-mingw32-{gcc,ar,ranlib,windres}; do
    command -v "$tool" >/dev/null || { echo "Missing $tool" >&2; exit 1; }
done
version=$(python3 - <<'PY'
import os
import re
import tomllib

with open("Cargo.toml", "rb") as manifest:
    version = tomllib.load(manifest)["workspace"]["package"]["version"]
if not re.fullmatch(r"(?:0|[1-9][0-9]*)(?:\.(?:0|[1-9][0-9]*)){2}", version) or any(
    int(part) > 65535 for part in version.split(".")
):
    raise SystemExit("Expected a numeric Cargo version X.Y.Z with each part <= 65535")
if os.environ.get("VERSION", version) != version:
    raise SystemExit(f"VERSION must match the Cargo workspace version {version}")
print(version)
PY
)
bin="$CARGO_TARGET_DIR/$target/release"
out="$CARGO_TARGET_DIR/windows"
mkdir -p "$out"
setup="$out/Swirl-$version-x64-setup.exe"
cargo build --locked --release --target "$target" -p swirl-cli -p swirl-gui --lib --bins
stage=$(mktemp -d "$out/.setup.XXXXXXXX")
trap 'rm -rf -- "$stage"' EXIT
staged="$stage/${setup##*/}"
(
    cd packaging/windows
    x86_64-w64-mingw32-windres "-DAPP_VERSION=$version" "-DAPP_VERSION_NUMBERS=${version//./,},0" \
        -DAPP_FILENAME=swirl-launcher.exe -i swirl.rc -O coff -o "$stage/launcher.o"
)
rustc --edition 2024 --target "$target" -C linker=x86_64-w64-mingw32-gcc \
    -C link-arg=-static -C link-arg="$stage/launcher.o" -C opt-level=s -C strip=symbols \
    packaging/windows/launcher.rs -o "$bin/swirl-launcher.exe"
python3 packaging/notices.py "$stage/THIRD-PARTY-NOTICES.txt"
makensis -WX -V2 "-DNOTICES=$stage/THIRD-PARTY-NOTICES.txt" "-DBIN=$bin" "-DOUTPUT=$staged" "-DVERSION=$version" packaging/windows/setup.nsi
test -s "$staged"
mv -f -- "$staged" "$setup"
printf '%s\n' "$setup"
