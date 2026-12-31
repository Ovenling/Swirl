#!/usr/bin/env bash
set -euo pipefail
root=$(cd "$(dirname "$0")/../.." && pwd)
output="$root/target/compositor-input"
mkdir -p "$output"
for protocol in virtual-keyboard virtual-pointer; do
  wayland-scanner client-header "$root/tests/compositors/protocols/$protocol.xml" "$output/$protocol.h"
  wayland-scanner private-code "$root/tests/compositors/protocols/$protocol.xml" "$output/$protocol.c"
done
cc "$root/tests/compositors/native-input.c" "$output/virtual-keyboard.c" "$output/virtual-pointer.c" \
  -I"$output" $(pkg-config --cflags --libs wayland-client xkbcommon) -o "$output/native-input"
echo "$output/native-input"
cc "$root/tests/compositors/native-ei.c" $(pkg-config --cflags --libs libei-1.0) -o "$output/native-ei"
echo "$output/native-ei"
c++ -shared -fPIC "$root/tests/compositors/observe-qpainter.cpp" \
  $(pkg-config --cflags --libs Qt6Gui) -ldl -o "$output/observe-qpainter.so"
echo "$output/observe-qpainter.so"
