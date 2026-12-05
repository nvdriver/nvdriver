# P104-100 VFIO DEVINIT diagnostic

This diagnostic ports the board-specific ROM parser, PMU PIO and phased
PCI adapter from 49555eb, 8f012de and abee76d onto e3e9d5c0. The parser
and PIO retain the Andy-Mask and Nouveau provenance in the source.
The matching stock VFIO control used 580.178.04 on guest 0000:03:00.0.
It progressed from POST=0/PFB=0 to POST=2/PFB=0x208 and passed a
4 KiB CUDA round-trip. The Rust scratch preflight stopped before WPR
on the initial zero capacity.

## Entry and ownership

In a dedicated x86 guest, the module parameter
`gp104_vfio_target=0000:03:00.0` selects a diagnostic-only module init
path. It requires the hypervisor CPU flag, NVIDIA PCI 10de:1b87 /
subsystem 10de:1237, the exact guest BDF and exclusive PCI/BAR0 ownership.
The normal PCI, RM and UVM drivers are not registered by this mode.
A bind or module load does not launch DEVINIT.

The guest-local attribute is `gp104_cold_devinit` on the bound PCI
function. It accepts `inspect` and `run-once`, with CAP_SYS_RAWIO.
The adapter validates the live BAR0 PROM against SHA256
`d7129f46b21c6c1b387a6bdeac3515d3a7bf979741ad7752fad31e8672e5ac1f`.
It also checks BOOT0, zero POST bit/PFB, PMU state and layout, PCI D0,
memory decoding, guest-visible Bus Master Enable clear and PCIe
Transactions Pending clear. No file supplied by the guest can
substitute for the live PROM. Inspect is read-only and does not
consume the attempt. Run-once performs these checks again.

The adapter consumes the attempt and pins the module before the first
possible PMU write. It reports the exact phase, last access, transport
error, POST, mailbox and PFB. Success requires mailbox completion,
POST bit 1 and stable raw PFB 0x208. Completion ends at DEVINIT.
No scratch reservation, WPR, ACR, FECS or CUDA path is entered.

The hypervisor bit and PCI snapshot are guest observations. They
cannot attest to host reset, DMA drain or exclusive ownership outside
the VM. The adapter does not request an SBR. A consumed attempt,
including success, stays isolated for the rest of the guest boot.
There is no in-guest stock handoff, retry or automatic recovery in
this diagnostic. Guest termination alone is insufficient evidence
for physical recovery or host stock rebind. Keep a separate host-side
recovery decision after any consumed attempt.

## Offline validation

Before launching on hardware, pass the full `tools/validate_all.sh`
gate on the exact revision in a quiet tree. Also run the board-specific
captured ROM fixture and the module static gate through `make modules`
on the matching kernel. The focused checks below can be run separately.

    cargo test --offline -p nv-rs-core
    NV_RS_P104_BOARD_ROM=/absolute/path/to/board.rom cargo test --offline -p nv-rs-core gpu::gp104_devinit::tests::p104_board_rom_offline -- --ignored --exact
    make modules

The fixture validates the ROM layout. The build and tests do not
establish guest PROM visibility, PMU execution or recovery.

## Prepared VFIO guest

The staging command assembles the kernel, initramfs and a one-use
launcher. It does not start QEMU or write PCI bind/reset attributes.
Pass the expected SHA256 from the verified module build via the mandatory
`--expected-sha256` option. The preparer checks a private copy of the
selected `.ko`, and the initramfs passes that same digest once to the
guest for verification before insmod. There is no built-in digest.
Use `--module` to select an alternate build, including the original
5611d8b3 module with its original expected digest. Use a fresh output
directory for each mode.

    python3 -B tools/vm/prepare_p104_devinit.py --mode inspect --out /absolute/path/inspect --qemu /absolute/path/qemu-system-x86_64 --module /absolute/path/nvidia_rs.ko --expected-sha256 "$EXPECTED_SHA256"
    python3 -B tools/vm/prepare_p104_devinit.py --mode run-once --out /absolute/path/run-once --qemu /absolute/path/qemu-system-x86_64 --module /absolute/path/nvidia_rs.ko --expected-sha256 "$EXPECTED_SHA256"

Each directory has its own initramfs and launch.sh. Use the generated
launch command only in an authorized hardware window. The host BDF
must already be 0000:03:00.0 with the exact PCI and subsystem IDs
and owned by vfio-pci. The launcher checks those properties. The
operator must independently verify IOMMU group isolation, group
membership and absence of other users before invoking it.
The launcher preserves the three-port q35 topology from the stock
control, uses the matching host kernel and stages the pinned module.
It needs KVM, access to the VFIO group, and the existing read-only
`/usr` share for guest Python. Before using the one-use launcher,
verify noninteractive authorization for the generated command
`sudo -n /usr/bin/timeout -k 5s 90s /absolute/path/qemu-system-x86_64 ...`.
The launcher supplies no ROM override. The live PROM must pass the
driver's hash check.

The inspect image sends only inspect. The run-once image repeats
inspect in its own guest and proceeds only after a new successful
terminal record. The launcher accepts one matching guest verdict,
records its serial log, and can be invoked only once per staged
directory. Its 90 s wall-clock limit can end the guest without a
terminal record. An issued run with missing confirmation leaves the
physical outcome unknown. The launcher never rebinds the board to
stock or restarts services.

The negative-path fixture and wrapper self-check need no PCI device.

    python3 -B tools/vm/test_p104_devinit.py
    python3 -B tools/vm/run_vfio_guest.py --self-check
