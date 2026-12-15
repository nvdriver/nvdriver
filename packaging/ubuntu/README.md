# Ubuntu Packaging for `nvdriver-p102` (NVIDIA P102-100)

This directory builds two native Ubuntu `.deb` packages for the P102-100 (`10de:1b07`) `nvdriver` kernel driver:

| Package | Best For | Auto-Rebuilds on New Kernels? | Target Host Needs Compiler/Rust? |
|---|---|---|---|
| **`nvdriver-p102-dkms_<ver>_amd64.deb`** | Primary Ubuntu hosts receiving `apt upgrade` kernel updates | **Yes** (DKMS `AUTOINSTALL=yes`) | Yes (`dkms`, `build-essential`, `linux-headers-*`, `rustc` + `x86_64-unknown-none`) |
| **`nvdriver-p102-modules-<kver>_<ver>_amd64.deb`** | Fast deployment to identical-kernel machines | Rebuild per kernel | **No** (prebuilt `.ko` only) |

---

## 1. Build the `.deb` Packages

On an Ubuntu build host with `dpkg-deb`, `gcc`/`make`, `python3`, `linux-headers-$(uname -r)`, and Rust (`1.100.0` with target `x86_64-unknown-none`):

```bash
./packaging/ubuntu/build-debs.sh
```

Outputs are written to `target/ubuntu-debs/`:
- `nvdriver-p102-dkms_<ver>_amd64.deb`
- `nvdriver-p102-modules-<kver>_<ver>_amd64.deb`
- `SHA256SUMS`

Useful flags:
- `--version 0.2.0` — set explicit Debian package version
- `--kver 7.0.0-44-generic` — target kernel version for the binary package
- `--dkms-only` / `--bin-only` — build only one package
- `--outdir /path/to/out` — choose a custom output directory

---

## 2. Install for Automatic Kernel Updates (Recommended: DKMS)

### Step A — Provision Pre-GSP Firmware (Required Before First Boot)

Extract the signed pre-GSP firmware packs (`gp107-acr.fw`, `gp107-pmu.fw`, `gp10x.fw`) from the NVIDIA `580.178.04` kernel object (`nv-kernel.o_binary`, either already installed under `/usr/src/nvidia-*-580.178.04/nvidia/` or unpacked with `sh NVIDIA-Linux-x86_64-580.178.04.run --extract-only`) into `/lib/firmware/nvidia-rs/580.178.04/` before loading `nvidia_rs` or rebooting:

```bash
sudo python3 tools/extract_gv100_firmware.py \
  --rm-object /path/to/580.178.04/nvidia/nv-kernel.o_binary \
  --family all \
  --out /lib/firmware/nvidia-rs/580.178.04/gv100.fw
```

### Step B — Install a Root-Owned Rust Toolchain

Because DKMS runs as `root` during `apt upgrade`, `dkms-build.sh` refuses user-writable toolchains under `/home/*` and only uses **root-owned, non-group/world-writable** paths (`/usr/local/rustup`, `/opt/nvdriver-rust/rustup`, `/root/.rustup`, `/usr/local/bin/rustc`, `/usr/bin/rustc`, or a root-owned `NVDRIVER_RUSTC` configured in `/etc/default/nvdriver-p102`):

```bash
sudo RUSTUP_HOME=/usr/local/rustup CARGO_HOME=/usr/local/cargo \
  rustup toolchain install 1.100.0 --profile minimal --target x86_64-unknown-none
```

### Step C — Install the DKMS `.deb`

```bash
sudo apt install ./target/ubuntu-debs/nvdriver-p102-dkms_*.deb
```

> **Host-wide blacklist note:** `/etc/modprobe.d/nvdriver-p102.conf` blacklists stock `nvidia`, `nvidia_drm`, `nvidia_modeset`, `nvidia_uvm`, and `nouveau` **across the entire host**, not only on `10de:1b07`. Do not install this package unmodified on a mixed-GPU host that needs stock `nvidia.ko` for another GPU.
>
> **Cold-boot first-open note:** When `nvidia_rs` runs cold DevInit-on-PMU POST itself on an un-posted P102-100 (`adapter_start.rs` `cold_posted` safety gate, bringup note `0x4c47_01f6`), that first runtime worker stays at boot clocks until it is retired (via `prepare_remove` → PCI unbind/rebind or module reload); the next runtime open on the now-POSTed card activates Boost 3.0, 5508 MHz MCLK, and PMU fan control.

What happens automatically:
1. Registers `/usr/src/nvdriver-p102-<ver>` with DKMS, compiles `nvidia_rs.ko` (plus companion modules), verifies the built ELF with `tools/check_kernel_module.py`, and installs into `/lib/modules/<kver>/updates/dkms/`.
2. Installs P102-100 defaults as preserved Debian `conffiles`:
   - `/etc/modprobe.d/nvdriver-p102.conf` (host-wide blacklist of stock `nvidia`/`nouveau`; enables `compat_chardev_major=1`, `uvm_sysfs_compat=1`, `gp107_pmu_runtime_clock_control=1`, `gp10x_mclk_p0=3`, `gp10x_boost3=1`, `gp10x_fan_pmu=1`, `gp10x_idle_p8=1`, `gp10x_power_hold_avg=1`)
   - `/etc/modules-load.d/nvdriver-p102.conf` (autoloads `nvidia_rs` at boot)
   - `/etc/udev/rules.d/70-nvdriver-p102.rules` (`0666` permissions + `/dev/nvidia-uvm` and `/dev/nvidia-uvm-tools` symlinks)
   - `/etc/default/nvdriver-p102` (optional root-owned override for `NVDRIVER_RUSTC` / `NVDRIVER_BUILD_JOBS`)
3. Whenever `apt upgrade` installs a new Ubuntu kernel + headers, `/etc/kernel/postinst.d/dkms` automatically invokes `dkms-build.sh` to compile, verify, and install `nvidia_rs.ko` for the new kernel before you reboot.

---

## 3. Day-2 Management (`nvdriver-p102-ctl`)

Both packages install `/usr/sbin/nvdriver-p102-ctl`:

```bash
# Inspect loaded driver, DKMS builds, firmware packs, and live hwmon telemetry
nvdriver-p102-ctl status

# Switch between Boost 3.0 (250 W default / 300 W via `sudo nvidia-smi -pl 300`)
# and Static Peak VF (1873 MHz + 1 Hz TSENSE guard + live PMU fan + P8 idle)
sudo nvdriver-p102-ctl mode boost3
sudo nvdriver-p102-ctl mode peak

# Manually rebuild DKMS for a specific kernel version
sudo nvdriver-p102-ctl rebuild 7.0.0-44-generic

# Check required pre-GSP firmware blobs (/lib/firmware/nvidia-rs/580.178.04/)
nvdriver-p102-ctl firmware-check
```

---

## 4. Clean Uninstall & Return to Stock NVIDIA

```bash
sudo apt purge nvdriver-p102-dkms
# (or: sudo apt purge nvdriver-p102-modules-$(uname -r))
sudo update-initramfs -u
sudo reboot
```

Purging removes the DKMS modules, `/etc/modprobe.d/nvdriver-p102.conf`, `/etc/modules-load.d/nvdriver-p102.conf`, and udev rules cleanly. Running `sudo update-initramfs -u` ensures the early-boot image no longer carries the stock NVIDIA blacklist before you reboot.
