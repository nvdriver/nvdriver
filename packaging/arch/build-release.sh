#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "$0")/../.."
tag=${1:?usage: build-release.sh vVERSION OUTPUT_DIRECTORY}
output=${2:?missing output directory}
if [[ ! $tag =~ ^v[0-9]+\.[0-9]+\.[0-9]+([.-][a-zA-Z0-9.-]+)?$ ]]; then
    echo "Invalid release tag: $tag" >&2
    exit 1
fi
if [[ $(uname -m) != x86_64 ]]; then
    echo "This package targets Arch Linux x86_64" >&2
    exit 1
fi

# Find the headers owned by the installed package, including inside a container
# where uname -r describes the host kernel.
header_version=$(pacman -Q linux-headers)
kernel_version=${header_version#linux-headers }
if [[ $(pacman -Q linux) != "linux $kernel_version" ]]; then
    echo "The linux and linux-headers package versions differ" >&2
    exit 1
fi
header_files=$(pacman -Qlq linux-headers)
kernel_build=$(awk '/^\/usr\/lib\/modules\/[^/]+\/build\/$/ { sub(/\/$/, ""); print }' <<< "$header_files")
if [[ ! -d $kernel_build ]]; then
    echo "Could not identify one installed Arch linux header tree" >&2
    exit 1
fi
kernel_release=$(make -sC "$kernel_build" kernelrelease)
[[ $kernel_build == "/usr/lib/modules/$kernel_release/build" ]]

mkdir -p "$output"
output=$(realpath "$output")
stage=$(mktemp -d)
trap 'rm -rf -- "$stage"' EXIT
# Arch's IBT-enabled kernel requires the nightly codegen flags selected by utils.mk.
toolchain=nightly-2026-11-29
rustup toolchain install "$toolchain" --profile minimal --target x86_64-unknown-none
rustc=$(rustup which --toolchain "$toolchain" rustc)
# Rebuild Rust objects if this checkout previously used the default compiler.
make -C src/nvidia clean
make -j"$(nproc)" VGX_BUILD= VGX_KVM_BUILD= VGX_DEVICE_VM_BUILD= RUSTC="$rustc" CONFIG_DEBUG_INFO_BTF_MODULES= \
    NV_RS_BUILD_MARKER_SHIMS=1 \
    modules KERNEL_SOURCES="$kernel_build"
module_dir="$stage/usr/lib/modules/$kernel_release/extramodules"
mkdir -p "$module_dir"
for module in nvidia nvidia_rs nvidia_uvm nvidia_rs_modeset nvidia_rs_drm nvidia_rs_peermem; do
    file="kernel-open/$module.ko"
    vermagic=$(modinfo -F vermagic "$file")
    [[ ${vermagic%% *} == "$kernel_release" ]]
    zstd -q -T0 "$file" -o "$module_dir/$module.ko.zst"
done

printf 'linux_package_version=%s\nkernel_release=%s\n' "$kernel_version" "$kernel_release" > "$stage/kernel-release.txt"
install -m644 NOTICE.txt "$stage/NOTICE.txt"
install -m644 licenses/supported-gpus.txt "$stage/supported-gpus.txt"
install -Dm644 packaging/arch/50-nvdriver.conf "$stage/etc/mkinitcpio.conf.d/50-nvdriver.conf"
install -Dm644 packaging/arch/61-nvdriver.rules "$stage/usr/lib/udev/rules.d/61-nvdriver.rules"
install -Dm644 packaging/arch/nvidia-persistenced-after-nvdriver.conf "$stage/usr/lib/systemd/system/nvidia-persistenced.service.d/after-nvdriver.conf"
install -Dm755 tools/nvdriverctl "$stage/usr/bin/nvdriverctl"
for script in dev_mode.sh dev_health.sh dev_reload.sh bind_dev_nodes.sh; do
    install -Dm755 "tools/$script" "$stage/usr/share/nvdriver/tools/$script"
done
install -Dm644 packaging/arch/62-nvdriver-dev.rules "$stage/usr/lib/udev/rules.d/62-nvdriver-dev.rules"
install -Dm755 tools/dev_mode.sh "$stage/usr/lib/nvdriver/dev_mode.sh"
asset="nvdriver-$tag-arch-linux-x86_64.tar.zst"
tar --zstd -cf "$output/$asset" -C "$stage" kernel-release.txt NOTICE.txt supported-gpus.txt usr etc
(cd "$output" && sha256sum "$asset" > "$asset.sha256")
