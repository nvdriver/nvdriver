# Persistent GSP firmware

nvdriver can load official signed GSP-RM images from a directory owned
independently of NVIDIA userspace packages. Keeping the images under
`/usr/lib/firmware/nvdriver/` preserves the releases used by nvdriver when
nvidia-utils replaces its own firmware files during an upgrade.

## Layout and lookup

Each release keeps its full version number:

```text
/usr/lib/firmware/nvdriver/580.178.04/gsp_tu10x.bin
/usr/lib/firmware/nvdriver/580.178.04/gsp_ga10x.bin
/usr/lib/firmware/nvdriver/580.196.07/gsp_ga10x.bin
/usr/lib/firmware/nvdriver/620.70.06/gsp_ga10x.bin
/usr/lib/firmware/nvdriver/620.73.04/gsp_ga10x.bin
/usr/lib/firmware/nvdriver/620.85.02/gsp_ga10x.bin
```

For an existing request such as `nvidia/580.178.04/gsp_ga10x.bin`, the Linux
adapter first requests `nvdriver/580.178.04/gsp_ga10x.bin`. Only `-ENOENT`
falls back to the original name. Other errors are returned to the caller.
The private lookup uses `request_firmware_direct`, avoiding a userspace
firmware-helper request for a missing optional private copy.

The existing GPU family and runtime select the image and supported release:

| Selection | Image policy |
| --- | --- |
| Turing TU10x/TU11x and GA100 | `gsp_tu10x.bin` |
| GA10x, Ada, Hopper and Blackwell GSP image families | `gsp_ga10x.bin` |
| Unified R580 runtime | Configured 580.196.07 is preferred when matching Booters are supported; default 580.178.04. Auto mode may try the other R580 release on ENOENT. |
| Separate R620 runtime | Existing ABI-specific candidate order, with 620.70.06, 620.73.04 and 620.85.02 and the configured release hint |

The existing parser checks the image version and per-chip signature sections.
Hardware bring-up support remains specific to each GPU and runtime.
The configured driver version is stored separately from userspace-negotiated
version overrides, so negotiation does not change the selected release.
See [the image policy](../src/nvidia/src/gpu/gsp_image.rs) and
[the version store](../src/nvidia/src/rmapi/client.rs).

Booter, bootloader, scrubber and FMC images retain their existing paths and
release-specific loading rules. Private lookup applies to the two versioned
GSP-RM image names. A private 580.178.04 Booter therefore cannot shadow a
580.196.07 companion request.

## Install published archives

The [nvdriver-firmware releases](https://github.com/nvdriver/nvdriver-firmware/releases)
already extract official NVIDIA installers and publish archives, checksums,
manifests and redistribution notices. Download the desired versions and
architecture, verify each archive against its published SHA-256 checksum,
and extract each archive into a separate directory.

The installer uses the Python 3.9+ standard library. Stage multiple releases
into a package root:

```sh
python3 tools/install_gsp_firmware.py \
    --destdir package-root extracted-580.178.04 extracted-620.70.06
```

The installer verifies every selected image and license against the archive
manifest before writing files. It copies images unchanged into
`usr/lib/firmware/nvdriver/<version>/`, installs notices under
`usr/share/licenses/nvdriver-firmware/<version>/`, and retains the manifest
under `usr/share/nvdriver/firmware/<version>/`.

Installed images are regular files with no dependency on the extraction
directory or nvidia-utils-owned paths. Adding or reinstalling a release
preserves other releases. Package maintainers can include the staged tree
in a standalone firmware package or nvdriver-git.

For an explicit host installation, use `--destdir /` with appropriate
privileges. Package maintainers can also install the tool under
`/usr/share/nvdriver/tools/install_gsp_firmware.py`.

## Early boot

The Arch `51-nvdriver-firmware.conf` mkinitcpio drop-in adds installed private `.bin`,
`.bin.xz` and `.bin.zst` files to `FILES`. Rebuild the initramfs after
installing or changing the private firmware set:

```sh
sudo install -Dm644 packaging/arch/51-nvdriver-firmware.conf \
    /etc/mkinitcpio.conf.d/51-nvdriver-firmware.conf
sudo mkinitcpio -P
```

Other initramfs builders should include the selected `nvdriver/<version>/`
directories when nvdriver loads before switching to the real root filesystem.

## Compatibility and tests

Firmware persistence lets userspace packages update without deleting retained
GSP images. Userspace compatibility continues to depend on the selected
RM/UVM profile and its implemented protocol coverage.

Run the offline regression:

```sh
python3 tests/offline/test_gsp_firmware_store.py
```

It runs the production C lookup against a file-backed firmware API fixture
and exercises the real installer and mkinitcpio drop-in. Cases cover both
image families, R580/R620 releases, missing-file fallback, error propagation,
580.196.07 selection, stock package replacement, integrity and coexistence.
The focused CI workflow also stages published 580.178.04 and 620.70.06
archives and compares installed bytes with the extracted originals.
