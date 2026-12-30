#!/bin/sh
# Build libnvidia-egl-wayland 1.1.18 with the 470.256.02 + synthetic Kepler Wayland fixes
# (SD-1951i).  Usage: build_egl_wayland_470.sh <egl-wayland-1.1.18-src> [build-dir]
set -eu
[ "$#" -ge 1 ] || { echo "usage: $0 EGL_WAYLAND_1_1_18_SRC [BUILD_DIR]" >&2; exit 2; }
src=$1
build=${2:-"$PWD/target/egl-wayland-1.1.18-470"}
root=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
[ -f "$src/src/wayland-eglsurface.c" ] || { echo "not an egl-wayland 1.1.18 source tree: $src" >&2; exit 2; }
if ! grep -q 'WlEglSurfaceLegacy' "$src/src/wayland-eglsurface.c"; then
    patch -d "$src" -p1 < "$root/tools/egl-wayland-1.1.18-470-synthetic.patch"
fi
meson setup "$build" "$src" >/dev/null
ninja -C "$build"
printf '%s\n' "$build/src/libnvidia-egl-wayland.so.1.1.18"
