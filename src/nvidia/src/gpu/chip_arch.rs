//! Multi-architecture GPU chip identity and HAL profile table for NVIDIA 580.178.04,
//! plus the Kepler/GK208 rows of the legacy 470.256.02 branch.
//!
//! Bit-exact decoding of `PMC_BOOT_0` (`0x0`) and `PMC_BOOT_42` (`0xa00`) follows
//! `_nv030823rm` (`nv-kernel.o_binary` 580.178.04). Class IDs follow `_nv041172rm`
//! (`gr_golden::method_class_kind`), and GSP-RM firmware defaults follow `_nv031458rm`
//! (`hardware::firmware_capability`).
//!
//! The Kepler rows are derived from NVIDIA 470.256.02 (`nv-kernel.o_binary`,
//! SHA-256 `f1a669292097e62ae6255cf5a62b5068cd5fe8a4157e5d0c38852d57d5038a43`): the chip
//! table `_nv014453rm` (`.rodata 0x167a0`) and the 470 class-recognition paths cited on
//! each `KEPLER_*` constant below. The full derivation is recorded in
//! `reports/kepler-gk208-470-class-and-arch-REA.md`; arms that still lack 470 evidence
//! carry a `// REA-pending:` comment.
use crate::hardware;

/// Decoded `PMC_BOOT_0` + `PMC_BOOT_42` fields matching `_nv030823rm` (`GPU+0xd00..0xd34`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BootId {
    /// `GPU+0xd00` / `GPU+0xd28`: `(boot42 >> 20) & 0x3f0` (e.g. `0x140` for GV100).
    pub architecture: u32,
    /// `GPU+0xd04` / `GPU+0xd24`: `(boot42 >> 20) & 0xf` (e.g. `0x0` for GV100).
    pub implementation: u32,
    /// `GPU+0xd0c`: `(boot42 >> 20) & 0x3ff`.
    pub chip_id: u32,
    /// `GPU+0xd2c`: `(boot42 >> 16) & 0xf` (major revision).
    pub major_rev: u32,
    /// `GPU+0xd30`: `(boot42 >> 12) & 0xf` (minor revision).
    pub minor_rev: u32,
    /// `GPU+0xd34`: `(boot42 >> 8) & 0xf` (minor extended revision).
    pub minor_ext_rev: u32,
    /// `GPU+0xd14`: legacy `PMC_BOOT_0` architecture (`((boot0 >> 3 & 0x20) | (boot0 >> 24 & 0x1f)) << 4`).
    pub boot0_arch: u32,
    /// `GPU+0xd10`: legacy `PMC_BOOT_0` implementation (`(boot0 >> 20) & 0xf`).
    pub boot0_impl: u32,
    /// `GPU+0xd18`: legacy `PMC_BOOT_0` major revision (`(boot0 >> 4) & 0xf`).
    pub boot0_major: u32,
    /// `GPU+0xd1c`: legacy `PMC_BOOT_0` minor revision (`boot0 & 0xf`).
    pub boot0_minor: u32,
}

impl BootId {
    /// Exact `_nv030823rm` decode of `(PMC_BOOT_0, PMC_BOOT_42)`.
    pub const fn decode(boot0: u32, boot42: u32) -> Self {
        let arch_impl_42 = boot42 >> 20;
        Self {
            architecture: arch_impl_42 & 0x3f0,
            implementation: arch_impl_42 & 0xf,
            chip_id: arch_impl_42 & 0x3ff,
            major_rev: (boot42 >> 16) & 0xf,
            minor_rev: (boot42 >> 12) & 0xf,
            minor_ext_rev: (boot42 >> 8) & 0xf,
            boot0_arch: (((boot0 >> 3) & 0x20) | ((boot0 >> 24) & 0x1f)) << 4,
            boot0_impl: (boot0 >> 20) & 0xf,
            boot0_major: (boot0 >> 4) & 0xf,
            boot0_minor: boot0 & 0xf,
        }
    }

    /// Alias of [`Self::decode`] matching `(PMC_BOOT_0, PMC_BOOT_42)` register inputs.
    pub const fn from_pmc_boot(pmc_boot_0: u32, pmc_boot_42: u32) -> Self {
        Self::decode(pmc_boot_0, pmc_boot_42)
    }

    /// 6-bit `PMC_BOOT_42` architecture number (`(boot42 >> 24) & 0x3f`, e.g. `0x14` for Volta).
    pub const fn boot42_arch(&self) -> u32 {
        self.architecture >> 4
    }

    /// Resolves the [`ArchFamily`] directly from this decoded `BootId`.
    pub const fn arch_family(&self) -> Option<ArchFamily> {
        ArchFamily::from_boot42_arch(self.boot42_arch())
    }

    /// Resolves the static [`ChipProfile`] for this decoded `BootId`.
    pub fn profile(&self) -> Option<ChipProfile> {
        profile_for(self.boot42_arch(), self.implementation)
    }
}

/// GPU architecture families supported by `nvdriver` (Kepler–Blackwell + 620.70.06 Rubin).
///
/// Variant order is ABI-visible (`DrmDisplayInfo::family` in `gpu/drm.rs` maps discriminant
/// `0..=10` to Maxwell1..Rubin), so `Kepler` is appended last (`11`) and no existing
/// discriminant moves.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArchFamily {
    Maxwell1,
    Maxwell2,
    Pascal,
    Volta,
    Turing,
    Ampere,
    Hopper,
    Ada,
    Blackwell1,
    Blackwell2,
    /// Rubin (`GR100`, `NV_PMC_BOOT_42_ARCHITECTURE_GR100 = 0x1c`, 620.70.06).
    Rubin,
    /// Kepler (`GK104`/`GK106`/`GK110`/`GK208`), the NVIDIA legacy 470.256.02 branch.
    ///
    /// `NV_PMC_BOOT_42_ARCHITECTURE_KEPLER = 0x10`, established from the 470 chip table
    /// `_nv014453rm` (`.rodata 0x167a0`, 82 x 12-byte `(architecture, implementation, soc)`
    /// rows): row 22 = `(0x10, 0x08, 0)` = **GK208**, row 23 = `(0x10, 0x06, 0)` = GK106, and
    /// row 24 = `(0x11, 0x07, 0)` = GM107, the row the 580 HAL table starts from.
    Kepler,
}

impl ArchFamily {
    /// Maps the 6-bit `PMC_BOOT_42` architecture field (`0x10..=0x1c`) to its family.
    pub const fn from_boot42_arch(arch: u32) -> Option<Self> {
        match arch {
            0x10 => Some(Self::Kepler),
            0x11 => Some(Self::Maxwell1),
            0x12 => Some(Self::Maxwell2),
            0x13 => Some(Self::Pascal),
            0x14 | 0x15 => Some(Self::Volta),
            0x16 => Some(Self::Turing),
            0x17 => Some(Self::Ampere),
            0x18 => Some(Self::Hopper),
            0x19 => Some(Self::Ada),
            0x1a => Some(Self::Blackwell1),
            0x1b => Some(Self::Blackwell2),
            0x1c => Some(Self::Rubin),
            _ => None,
        }
    }

    /// GMMU page-table format version for this architecture family.
    ///
    /// Kepler shares Maxwell's GMMU v1 descriptor family: the 470 HAL binder
    /// `_nv003112rm` (`.text 0x8aaaa0`) selects `_nv021912rm` (level), `_nv021916rm`
    /// (dual PDE) and `_nv021929rm` (PTE) for its **format-1** descriptors — the same
    /// level/PDE/PTE split the Maxwell `Ver1` arms in `mmu/` already model.
    pub const fn mmu_format(self) -> MmuFormat {
        match self {
            Self::Kepler | Self::Maxwell1 | Self::Maxwell2 => MmuFormat::Ver1,
            Self::Pascal | Self::Volta | Self::Turing | Self::Ampere | Self::Ada => MmuFormat::Ver2,
            Self::Hopper | Self::Blackwell1 | Self::Blackwell2 | Self::Rubin => MmuFormat::Ver3,
        }
    }

    /// Returns `true` for pre-GSP architectures (Kepler, Maxwell, Pascal, Volta).
    ///
    /// Kepler is the oldest pre-GSP family: `hardware::firmware_capability` reports
    /// unsupported for `boot42_arch = 0x10`, matching the 470 branch that has no GSP-RM.
    pub const fn is_pre_gsp(self) -> bool {
        matches!(
            self,
            Self::Kepler | Self::Maxwell1 | Self::Maxwell2 | Self::Pascal | Self::Volta
        )
    }

    /// Returns `true` for GSP-RM architectures (Turing, Ampere, Ada, Hopper, Blackwell).
    pub const fn uses_gsp_rm(self) -> bool {
        !self.is_pre_gsp()
    }
}

/// GPU MMU page-table format version.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MmuFormat {
    /// Kepler / Maxwell (2-level PDE/PTE).
    Ver1,
    /// Pascal / Volta / Turing / Ampere / Ada (5-level 49-bit VA).
    Ver2,
    /// Hopper / Blackwell (5-level 57-bit VA, 512 MiB pages).
    Ver3,
}

/// Static HAL profile for a discrete GPU chip in NVIDIA 580.178.04.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChipProfile {
    pub family: ArchFamily,
    pub boot42_arch: u8,
    pub boot42_impl: u8,
    pub mmu_format: MmuFormat,
    /// Primary Compute class ID (verified against `_nv041172rm`).
    pub compute_class: u16,
    /// Primary 3D class ID (verified against `_nv041172rm`).
    pub three_d_class: u16,
    /// Primary GPFIFO channel class ID (verified against `_nv000100rm`).
    pub channel_class: u16,
    /// Primary DMA Copy Engine class ID (verified against `_nv039713rm`).
    pub copy_engine_class: u16,
    /// Primary Usermode doorbell class ID (verified against `_nv046795rm` / `.rodata` class tables).
    pub usermode_class: Option<u16>,
    /// Shipped 580.178.04 GSP-RM ELF firmware filename (`gsp_tu10x.bin` or `gsp_ga10x.bin`), when supported.
    pub gsp_firmware: Option<&'static str>,
    /// GSP-RM capability from `_nv031458rm` (`hardware::firmware_capability`).
    pub gsp_supported: bool,
    pub gsp_default: bool,
}

/// Exact `_nv000100rm` GPFIFO channel class recognition for NVIDIA 580.178.04.
pub const fn is_gpfifo_class(class_id: u16) -> bool {
    matches!(
        class_id,
        0x906f
            | 0xa06f
            | 0xa16f
            | 0xb06f
            | 0xc06f
            | 0xc36f
            | 0xc46f
            | 0xc56f
            | 0xc86f
            | 0xc96f
            | 0xca6f
    )
}

/// Exact `_nv039713rm` DMA Copy Engine class recognition for NVIDIA 580.178.04.
pub const fn is_copy_engine_class(class_id: u16) -> bool {
    matches!(
        class_id,
        0xb0b5 | 0xc0b5 | 0xc1b5 | 0xc3b5 | 0xc5b5 | 0xc6b5 | 0xc7b5 | 0xc8b5 | 0xc9b5 | 0xcab5
    )
}

/// `KEPLER_CHANNEL_GPFIFO_A` (`NV_A06F`), the Kepler GPFIFO channel class.
///
/// Verified in NVIDIA 470.256.02, not inferred from the 580 tables.
///
/// `_nv035877rm` (`.text 0x6c7f10`) probes the supported GPFIFO classes before picking one
/// and lands on `0xa06f` (`mov $0xa06f,%esi` at `0x6c8283` -> `movl $0xa06f,0x30(%rbp)` at
/// `0x6c878c`); `_nv037228rm` (`.text 0x6e71c0`) has the same
/// `mov $0xa06f,%esi` / `mov $0xa06f,%r15d` fallback at `0x6e75cc` / `0x6e78ab`.
/// `_nv000076rm` (`.text 0x3b4570`) recognizes `0xa06f` (with `0xa16f`/`0xa26f`) in the same
/// arm as `0x906f` (`cmp $0xa06f,%edi` at `0x3b4628`).
pub const KEPLER_CHANNEL_GPFIFO_A: u16 = 0xa06f;

/// `KEPLER_A` (`NV_A097`), the Kepler 3D (graphics) class.
///
/// `_nv025566rm` (`.text 0x4fbe40`, the 470 twin of the 580 `_nv041172rm`) maps `0xa097`
/// to method-class kind `0` (3D): `cmp $0xa097,%edx` at `0x4fbe5c` ->
/// `movl $0x0,(%rcx)` at `0x4fbefc`.
pub const KEPLER_A: u16 = 0xa097;

/// `KEPLER_COMPUTE_A` (`NV_A0C0`), the Kepler compute class.
///
/// `_nv025566rm` (`.text 0x4fbe40`) maps `0xa0c0` to kind `3` (compute):
/// `cmp $0xa0c0,%edx` at `0x4fbfe0` -> `movl $0x3,(%rcx)` at `0x4fbee2`.
/// `_nv020953rm` (`.text 0x85de0`) recognizes it in the same compute arm as
/// `0xb0c0`..`0xc7c0`: `cmp $0xa0c0,%eax` at `0x85f8d`.
pub const KEPLER_COMPUTE_A: u16 = 0xa0c0;

/// `KEPLER_DMA_COPY_A` (`NV_A0B5`), the Kepler DMA Copy Engine class.
///
/// Three independent 470 consumers recognize `0xa0b5`: `_nv020953rm`
/// (`.text 0x85de0`, `cmp $0xa0b5,%eax` at `0x85f36`), `_nv014220rm`
/// (`.text 0xe84b0`, `cmp $0xa0b5,%ebx` at `0xe8528`) and `_nv008841rm`
/// (`.text 0x381920`, `cmp $0xa0b5,%edx` at `0x381ac9`). This matches the pr-143 research
/// (`_nv020953rm` recognizes it, plus the cited open-gpu-doc `cla0b5.h` copy-class header).
pub const KEPLER_DMA_COPY_A: u16 = 0xa0b5;

/// Canonical `(compute_class, three_d_class, channel_class, copy_engine_class)` tuple
/// for any discrete `(ArchFamily, boot42_impl)` pair. Shared by `profile_for()` and
/// `rmapi::providers::class_db::map_class_for_arch()` so architecture class tables stay in sync.
pub const fn arch_classes(family: ArchFamily, boot42_impl: u32) -> (u16, u16, u16, u16) {
    match (family, boot42_impl) {
        // GK208 is (arch 0x10, impl 0x8) and GK106 (arch 0x10, impl 0x6); both rows carry the
        // same Kepler class IDs. See `KEPLER_A` / `KEPLER_COMPUTE_A` /
        // `KEPLER_CHANNEL_GPFIFO_A` / `KEPLER_DMA_COPY_A` for the 470 evidence per class.
        (ArchFamily::Kepler, _) => (
            KEPLER_COMPUTE_A,
            KEPLER_A,
            KEPLER_CHANNEL_GPFIFO_A,
            KEPLER_DMA_COPY_A,
        ),
        (ArchFamily::Maxwell1, _) => (0xb0c0, 0xb097, 0xb06f, 0xb0b5),
        (ArchFamily::Maxwell2, _) => (0xb1c0, 0xb197, 0xb06f, 0xb0b5),
        (ArchFamily::Pascal, 0) => (0xc0c0, 0xc097, 0xc06f, 0xc0b5),
        (ArchFamily::Pascal, _) => (0xc1c0, 0xc197, 0xc06f, 0xc1b5),
        (ArchFamily::Volta, _) => (0xc3c0, 0xc397, 0xc36f, 0xc3b5),
        (ArchFamily::Turing, _) => (0xc5c0, 0xc597, 0xc46f, 0xc5b5),
        (ArchFamily::Ampere, 0) => (0xc6c0, 0xc697, 0xc56f, 0xc6b5),
        (ArchFamily::Ampere, _) => (0xc7c0, 0xc797, 0xc56f, 0xc7b5),
        (ArchFamily::Ada, _) => (0xc9c0, 0xc997, 0xc56f, 0xc7b5),
        (ArchFamily::Hopper, _) => (0xcbc0, 0xcb97, 0xc86f, 0xc8b5),
        (ArchFamily::Blackwell1, _) => (0xcdc0, 0xcd97, 0xc96f, 0xc9b5),
        (ArchFamily::Blackwell2, _) => (0xcec0, 0xce97, 0xca6f, 0xcab5),
        (ArchFamily::Rubin, _) => (0xcfc0, 0xcf97, 0xcb6f, 0xcbb5),
    }
}

/// Resolves the static HAL profile for any discrete `(boot42_arch, boot42_impl)` pair
/// supported by NVIDIA 580.178.04.
pub fn profile_for(boot42_arch: u32, boot42_impl: u32) -> Option<ChipProfile> {
    let family = ArchFamily::from_boot42_arch(boot42_arch)?;
    let (compute_class, three_d_class, channel_class, copy_engine_class) =
        arch_classes(family, boot42_impl);
    let usermode_class = match family {
        // REA-pending: Kepler has no usermode-doorbell class. The 470 class-recognition
        // paths consulted for this profile (`_nv020953rm` at `.text 0x85de0`, which does
        // list the UVM fault/access-counter classes `0xb069`/`0xc369`/`0xc365`) never
        // mention a Kepler `0xa0xx` usermode class, and the 470 UVM path the pr-143
        // research decoded publishes GPFIFO entries through `0xa06f` instead. Keep the
        // conservative `None` (as for Maxwell1/Maxwell2/Pascal) rather than invent one.
        ArchFamily::Kepler | ArchFamily::Maxwell1 | ArchFamily::Maxwell2 | ArchFamily::Pascal => {
            None
        }
        ArchFamily::Volta => Some(0xc361),
        ArchFamily::Turing | ArchFamily::Ampere | ArchFamily::Ada => Some(0xc461),
        ArchFamily::Hopper
        | ArchFamily::Blackwell1
        | ArchFamily::Blackwell2
        | ArchFamily::Rubin => Some(0xc661),
    };
    let boot42 = ((boot42_arch & 0x3f) << 24) | ((boot42_impl & 0xf) << 20);
    let cap = hardware::firmware_capability(boot42, false, false);
    let gsp_firmware = if !cap.supported {
        None
    } else if family == ArchFamily::Turing || (family == ArchFamily::Ampere && boot42_impl == 0) {
        Some("gsp_tu10x.bin")
    } else {
        Some("gsp_ga10x.bin")
    };
    Some(ChipProfile {
        family,
        boot42_arch: boot42_arch as u8,
        boot42_impl: boot42_impl as u8,
        mmu_format: family.mmu_format(),
        compute_class,
        three_d_class,
        channel_class,
        copy_engine_class,
        usermode_class,
        gsp_firmware,
        gsp_supported: cap.supported,
        gsp_default: cap.default_enabled,
    })
}

/// Shared Tegra SoC identifiers supported in NVIDIA 580.178.04 (`hardware::soc_key`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TegraSocId {
    /// Tegra194 (Xavier, GV11B Volta iGPU, `soc_key = 0x194`).
    T194,
    /// Tegra234 (Orin, GA10B Ampere iGPU, `soc_key = 0x234`, alias `0x23a -> 0x234`).
    T234,
    /// Tegra264 (Thor, GB20B Blackwell2 iGPU, `soc_key = 0x264`).
    T264,
}

impl TegraSocId {
    /// Canonical `soc_key` value (`(hidrev_chip_id << 4) | minor_nib`) from `hardware::soc_key`.
    pub const fn soc_key(self) -> u32 {
        match self {
            Self::T194 => 0x194,
            Self::T234 => 0x234,
            Self::T264 => 0x264,
        }
    }

    /// Resolves a `TegraSocId` from a raw `PMC_BOOT_0` / HIDREV register using `hardware::soc_key`.
    pub fn from_boot0(boot0: u32) -> Option<Self> {
        Self::from_soc_key(hardware::soc_key(boot0))
    }

    /// Resolves a `TegraSocId` from an already-decoded `soc_key`.
    pub const fn from_soc_key(key: u32) -> Option<Self> {
        match key {
            0x194 => Some(Self::T194),
            0x234 => Some(Self::T234),
            0x264 => Some(Self::T264),
            _ => None,
        }
    }
}

/// Shared Tegra SoC architecture/boot-ID/MMU/display/GSP descriptor in NVIDIA 580.178.04.
///
/// Reflects `_nv031458rm` (`hardware::firmware_capability` with `soc_display`),
/// `hardware::soc_key` (`0x23a -> 0x234` Orin remap), `abi/mmu/blackwell_mmu.c`
/// integrated sysmem-only MMU mode, and `rm_init_tegra_dynamic_power_management`
/// railgating support.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TegraSocProfile {
    pub soc_id: TegraSocId,
    pub name: &'static str,
    pub soc_key: u32,
    pub hidrev_chip_id: u8,
    pub gpu_family: ArchFamily,
    pub boot42_arch: u8,
    pub boot42_impl: u8,
    pub mmu_format: MmuFormat,
    /// Integrated Tegra iGPUs have no dedicated vidmem and use sysmem apertures only.
    pub integrated_sysmem_only: bool,
    /// SoC display engine (nvdisplay / DCE) present alongside the iGPU.
    pub has_soc_display: bool,
    /// Tegra PCI/platform iGPU railgating support (`rm_init_tegra_dynamic_power_management`).
    pub supports_railgating: bool,
    pub compute_class: u16,
    pub three_d_class: u16,
    pub channel_class: u16,
    pub copy_engine_class: u16,
    pub usermode_class: u16,
    /// Whether the iGPU supports GSP-RM (`false` on pre-GSP Volta `T194`/`GV11B`,
    /// `arch=0x15`, which lacks GSP hardware; for Turing+ SoCs matches
    /// `_nv031458rm(boot42, soc_display=true, vgpu_host=false)`).
    pub gsp_supported: bool,
    /// Whether GSP-RM is enabled by default (always `false` on pre-GSP Volta `T194` and
    /// on Turing+ Tegra SoCs with `soc_display=true`, including `GB20B` `arch=0x1b, impl=0xb`).
    pub gsp_default: bool,
}

/// Static table of shared Tegra SoC descriptors (`T194` Xavier, `T234` Orin, `T264` Thor).
pub const TEGRA_SOC_PROFILES: [TegraSocProfile; 3] = [
    TegraSocProfile {
        soc_id: TegraSocId::T194,
        name: "Tegra194 (Xavier / GV11B)",
        soc_key: 0x194,
        hidrev_chip_id: 0x19,
        gpu_family: ArchFamily::Volta,
        boot42_arch: 0x15,
        boot42_impl: 0xb,
        mmu_format: MmuFormat::Ver2,
        integrated_sysmem_only: true,
        has_soc_display: true,
        supports_railgating: true,
        compute_class: 0xc3c0,
        three_d_class: 0xc397,
        channel_class: 0xc36f,
        copy_engine_class: 0xc3b5,
        usermode_class: 0xc361,
        gsp_supported: false,
        gsp_default: false,
    },
    TegraSocProfile {
        soc_id: TegraSocId::T234,
        name: "Tegra234 (Orin / GA10B)",
        soc_key: 0x234,
        hidrev_chip_id: 0x23,
        gpu_family: ArchFamily::Ampere,
        boot42_arch: 0x17,
        boot42_impl: 0xb,
        mmu_format: MmuFormat::Ver2,
        integrated_sysmem_only: true,
        has_soc_display: true,
        supports_railgating: true,
        compute_class: 0xc7c0,
        three_d_class: 0xc797,
        channel_class: 0xc56f,
        copy_engine_class: 0xc6b5,
        usermode_class: 0xc661,
        gsp_supported: true,
        gsp_default: false,
    },
    TegraSocProfile {
        soc_id: TegraSocId::T264,
        name: "Tegra264 (Thor / GB20B)",
        soc_key: 0x264,
        hidrev_chip_id: 0x26,
        gpu_family: ArchFamily::Blackwell2,
        boot42_arch: 0x1b,
        boot42_impl: 0xb,
        mmu_format: MmuFormat::Ver3,
        integrated_sysmem_only: true,
        has_soc_display: true,
        supports_railgating: true,
        compute_class: 0xcec0,
        three_d_class: 0xce97,
        channel_class: 0xca6f,
        copy_engine_class: 0xcab5,
        usermode_class: 0xc661,
        gsp_supported: true,
        gsp_default: false,
    },
];

/// Looks up the shared Tegra SoC descriptor for a [`TegraSocId`].
pub const fn tegra_soc_profile(soc_id: TegraSocId) -> &'static TegraSocProfile {
    match soc_id {
        TegraSocId::T194 => &TEGRA_SOC_PROFILES[0],
        TegraSocId::T234 => &TEGRA_SOC_PROFILES[1],
        TegraSocId::T264 => &TEGRA_SOC_PROFILES[2],
    }
}

/// Resolves a shared Tegra SoC descriptor directly from a raw `PMC_BOOT_0` / HIDREV register.
pub fn tegra_soc_profile_for_boot0(boot0: u32) -> Option<&'static TegraSocProfile> {
    TegraSocId::from_boot0(boot0).map(tegra_soc_profile)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gpu::gr_golden::method_class_kind;

    #[test]
    fn kepler_gk208_boot_decode_and_profile_match_the_470_chip_table() {
        // This host's only NVIDIA GPU: a GK208M GeForce GT 740M, `lspci -n -s 01:00.0` ->
        // `10de:1292` rev a1. Nouveau probes it as `NVIDIA GK208 (108120a1)`, i.e.
        // `PMC_BOOT_0 = 0x1080_00a1`, and `PMC_BOOT_42 = 0x1080_0000`.
        let id = BootId::decode(0x1080_00a1, 0x1080_0000);
        assert_eq!(id.architecture, 0x100);
        assert_eq!(id.implementation, 0x8);
        assert_eq!(id.chip_id, 0x108);
        assert_eq!(id.major_rev, 0x0);
        assert_eq!(id.minor_rev, 0x0);
        assert_eq!(id.minor_ext_rev, 0x0);
        // `PMC_BOOT_0` legacy fields: arch nibble 0x10 (shifted left by 4), impl 0x8,
        // major rev 0xa (silicon step A1), minor rev 0x1.
        assert_eq!(id.boot0_arch, 0x100);
        assert_eq!(id.boot0_impl, 0x8);
        assert_eq!(id.boot0_major, 0xa);
        assert_eq!(id.boot0_minor, 0x1);
        assert_eq!(id.boot42_arch(), 0x10);
        // 470 chip table `_nv014453rm` (`.rodata 0x167a0`) row 22 is `(0x10, 0x08, 0)`:
        // the same (arch, impl) this decode produces.
        assert_eq!(id.arch_family(), Some(ArchFamily::Kepler));
        // `PMC_BOOT_0` of a discrete Kepler part decodes to a non-Tegra `soc_key`
        // (`hardware::soc_key(0x1080_00a1) == 0xa`), so no Tegra SoC descriptor applies.
        assert_eq!(hardware::soc_key(0x1080_00a1), 0xa);
        assert!(TegraSocId::from_boot0(0x1080_00a1).is_none());
        assert!(tegra_soc_profile_for_boot0(0x1080_00a1).is_none());

        let prof = profile_for(0x10, 0x8).expect("GK208 (0x10, 0x8) must resolve to Kepler");
        assert_eq!(prof.family, ArchFamily::Kepler);
        assert_eq!(prof.boot42_arch, 0x10);
        assert_eq!(prof.boot42_impl, 0x8);
        assert_eq!(prof.mmu_format, MmuFormat::Ver1);
        // 470 class-recognition evidence per class (see the const definitions above).
        assert_eq!(prof.compute_class, KEPLER_COMPUTE_A);
        assert_eq!(prof.three_d_class, KEPLER_A);
        assert_eq!(prof.channel_class, KEPLER_CHANNEL_GPFIFO_A);
        assert_eq!(prof.copy_engine_class, KEPLER_DMA_COPY_A);
        assert_eq!(prof.usermode_class, None);
        // Pre-GSP: `hardware::firmware_capability` reports unsupported for arch 0x10.
        assert!(!prof.gsp_supported);
        assert!(!prof.gsp_default);
        assert_eq!(prof.gsp_firmware, None);
        assert_eq!(id.profile(), Some(prof));

        assert!(ArchFamily::Kepler.is_pre_gsp());
        assert!(!ArchFamily::Kepler.uses_gsp_rm());
        // GK106 is row 23 of the same 470 table: `(0x10, 0x06, 0)`.
        let gk106 = profile_for(0x10, 0x6).expect("GK106 (0x10, 0x6) must resolve to Kepler");
        assert_eq!(gk106.family, ArchFamily::Kepler);
        assert_eq!(gk106.compute_class, KEPLER_COMPUTE_A);
        assert_eq!(gk106.three_d_class, KEPLER_A);
        assert_eq!(gk106.channel_class, KEPLER_CHANNEL_GPFIFO_A);
        assert_eq!(gk106.copy_engine_class, KEPLER_DMA_COPY_A);
        // Fermi/other pre-Kepler archs are still unknown to the Rust family map.
        assert_eq!(ArchFamily::from_boot42_arch(0x0f), None);
    }

    #[test]
    fn kepler_gk208_is_absent_from_the_580_chip_table_and_gpfifo_oracle() {
        // GK208 lives in the legacy 470 branch, so 580.178.04's `hardware::CHIPS`
        // table has no (0x10, 0x8) row and the 580 dispatcher cannot resolve it: the
        // 43-discrete-chip invariant in the 580 test above must stay at 43.
        assert!(!hardware::CHIPS
            .iter()
            .any(|t| t.architecture == 0x10 && t.implementation == 0x8));
        assert!(!hardware::CHIPS.iter().any(|t| t.architecture == 0x10));
        assert_eq!(
            hardware::chip_dispatch(0x1080_00a1, 0x1080_0000, &[true; 113]),
            None
        );
        // The Kepler GPFIFO class is one the 580 `_nv000100rm` oracle already recognises,
        // so the Kepler profile passes the in-tree channel/copy cross-checks.
        assert!(is_gpfifo_class(KEPLER_CHANNEL_GPFIFO_A));
        // ... and the 470-derived 3D/compute classes carry the same kind encoding the
        // 580 `_nv041172rm` uses (`0` = 3D, `3` = Compute).
        assert_eq!(method_class_kind(KEPLER_A), 0);
        // `is_copy_engine_class` is the 580 `_nv039713rm` oracle and stays 580-only:
        // 0xa0b5 is a 470 class (`KEPLER_DMA_COPY_A`), so this asserts the oracle's
        // scope rather than a value the 580 binary ever recognises.
        assert!(!is_copy_engine_class(KEPLER_DMA_COPY_A));
    }

    #[test]
    fn gv100_boot_decode_matches_nv030823rm() {
        let id = BootId::decode(0x1400_00a1, 0x1401_0000);
        assert_eq!(id.architecture, 0x140);
        assert_eq!(id.implementation, 0x0);
        assert_eq!(id.chip_id, 0x140);
        assert_eq!(id.major_rev, 0x1);
        assert_eq!(id.boot0_arch, 0x140);
        assert_eq!(id.boot0_major, 0xa);
        assert_eq!(id.boot0_minor, 0x1);
        assert_eq!(id.boot42_arch(), 0x14);
    }

    #[test]
    fn every_discrete_580_chip_tuple_has_verified_profile_and_classes() {
        let mut discrete_count = 0usize;
        for chip in &hardware::CHIPS {
            if chip.architecture == 0 || chip.soc != 0 {
                continue;
            }
            discrete_count += 1;
            let prof = profile_for(chip.architecture, chip.implementation)
                .expect("every 580.178.04 discrete chip must have a profile");
            assert_eq!(u32::from(prof.boot42_arch), chip.architecture);
            assert_eq!(u32::from(prof.boot42_impl), chip.implementation);
            // Cross-check against `_nv041172rm` (3 = Compute, 0 = 3D),
            // `_nv000100rm` (GPFIFO channel), and `_nv039713rm` (DMA Copy Engine).
            assert_eq!(method_class_kind(prof.compute_class), 3);
            assert_eq!(method_class_kind(prof.three_d_class), 0);
            assert!(is_gpfifo_class(prof.channel_class));
            assert!(is_copy_engine_class(prof.copy_engine_class));
            // Cross-check GSP capability against `_nv031458rm`.
            let boot42 = (chip.architecture << 24) | (chip.implementation << 20);
            let cap = hardware::firmware_capability(boot42, false, false);
            assert_eq!(prof.gsp_supported, cap.supported);
            assert_eq!(prof.gsp_default, cap.default_enabled);
            assert_eq!(prof.gsp_firmware.is_some(), cap.supported);
        }
        assert_eq!(discrete_count, 43);
        assert_eq!(profile_for(0x14, 0x0).unwrap().usermode_class, Some(0xc361));
        assert_eq!(
            profile_for(0x16, 0x2).unwrap().gsp_firmware,
            Some("gsp_tu10x.bin")
        );
        assert_eq!(
            profile_for(0x17, 0x0).unwrap().gsp_firmware,
            Some("gsp_tu10x.bin")
        );
        assert_eq!(
            profile_for(0x17, 0x2).unwrap().gsp_firmware,
            Some("gsp_ga10x.bin")
        );
        assert_eq!(
            profile_for(0x18, 0x0).unwrap().gsp_firmware,
            Some("gsp_ga10x.bin")
        );
        // GA100 uses AMPERE_DMA_COPY_A (0xc6b5); GA10x (including GA107 / RTX 3050 Mobile)
        // and AD10x use AMPERE_DMA_COPY_B (0xc7b5) and TURING_USERMODE_A (0xc461).
        let ga100 = profile_for(0x17, 0x0).unwrap();
        assert_eq!(ga100.copy_engine_class, 0xc6b5);
        assert_eq!(ga100.usermode_class, Some(0xc461));
        let ga107 = profile_for(0x17, 0x7).unwrap();
        assert_eq!(ga107.compute_class, 0xc7c0);
        assert_eq!(ga107.channel_class, 0xc56f);
        assert_eq!(ga107.copy_engine_class, 0xc7b5);
        assert_eq!(ga107.usermode_class, Some(0xc461));
        assert_eq!(ga107.gsp_firmware, Some("gsp_ga10x.bin"));
        let ad107 = profile_for(0x19, 0x7).unwrap();
        assert_eq!(ad107.copy_engine_class, 0xc7b5);
        assert_eq!(ad107.usermode_class, Some(0xc461));
        assert_eq!(profile_for(0x18, 0x0).unwrap().usermode_class, Some(0xc661));
    }

    #[test]
    fn blackwell_gb20b_disables_gsp_default_per_nv031458rm() {
        let gb202 = profile_for(0x1b, 0x2).unwrap();
        assert!(gb202.gsp_supported && gb202.gsp_default);
        assert_eq!(gb202.mmu_format, MmuFormat::Ver3);

        let gb20b = profile_for(0x1b, 0xb).unwrap();
        assert!(gb20b.gsp_supported && !gb20b.gsp_default);
    }

    #[test]
    fn gv11b_boot_decode_and_profile_match_xavier_hardware() {
        let id = BootId::decode(0x15b0_00a2, 0x15b0_00a2);
        assert_eq!(id.architecture, 0x150);
        assert_eq!(id.implementation, 0xb);
        assert_eq!(id.chip_id, 0x15b);
        assert_eq!(id.major_rev, 0x0);
        assert_eq!(id.minor_rev, 0x0);
        assert_eq!(id.minor_ext_rev, 0x0);
        assert_eq!(id.boot0_arch, 0x150);
        assert_eq!(id.boot0_impl, 0xb);
        assert_eq!(id.boot0_major, 0xa);
        assert_eq!(id.boot0_minor, 0x2);
        assert_eq!(id.boot42_arch(), 0x15);
        assert_eq!(id.arch_family(), Some(ArchFamily::Volta));

        let prof = profile_for(0x15, 0xb).expect("GV11B (0x15, 0xb) must resolve to Volta profile");
        assert_eq!(prof.family, ArchFamily::Volta);
        assert_eq!(prof.boot42_arch, 0x15);
        assert_eq!(prof.boot42_impl, 0xb);
        assert_eq!(prof.mmu_format, MmuFormat::Ver2);
        assert_eq!(prof.compute_class, 0xc3c0);
        assert_eq!(prof.three_d_class, 0xc397);
        assert_eq!(prof.channel_class, 0xc36f);
        assert_eq!(prof.copy_engine_class, 0xc3b5);
        assert_eq!(prof.usermode_class, Some(0xc361));
        assert_eq!(prof.gsp_firmware, None);
        assert!(!prof.gsp_supported);
        assert!(!prof.gsp_default);
        assert_eq!(id.profile(), Some(prof));
    }

    #[test]
    fn tegra_soc_descriptors_match_580_classes_and_gsp_policy() {
        for prof in &TEGRA_SOC_PROFILES {
            assert_eq!(method_class_kind(prof.compute_class), 3);
            assert_eq!(method_class_kind(prof.three_d_class), 0);
            assert!(is_gpfifo_class(prof.channel_class));
            assert!(is_copy_engine_class(prof.copy_engine_class));
            assert!(prof.integrated_sysmem_only);
            assert!(prof.has_soc_display);
            assert!(prof.supports_railgating);
            if prof.soc_id == TegraSocId::T194 {
                // T194 (GV11B, arch=0x15) is pre-GSP Volta: never supports GSP-RM.
                assert!(!prof.gsp_supported);
                assert!(!prof.gsp_default);
            } else {
                let boot42 =
                    (u32::from(prof.boot42_arch) << 24) | (u32::from(prof.boot42_impl) << 20);
                let cap = hardware::firmware_capability(boot42, prof.has_soc_display, false);
                assert_eq!(prof.gsp_supported, cap.supported);
                assert_eq!(prof.gsp_default, cap.default_enabled);
            }
        }
        // T194 (Xavier)
        let t194 = tegra_soc_profile_for_boot0(0x0000_1940).unwrap();
        assert_eq!(t194.soc_id, TegraSocId::T194);
        assert_eq!(t194.boot42_arch, 0x15);
        assert_eq!(t194.boot42_impl, 0xb);
        assert_eq!(t194.mmu_format, MmuFormat::Ver2);
        assert!(!t194.gsp_supported);
        assert!(!t194.gsp_default);
        // T234 (Orin) direct and 0x23a -> 0x234 alias from hardware::soc_key
        let t234 = tegra_soc_profile_for_boot0(0x0000_2340).unwrap();
        assert_eq!(t234.soc_id, TegraSocId::T234);
        let t234_alias = tegra_soc_profile_for_boot0(0x0000_23a0).unwrap();
        assert_eq!(t234_alias.soc_id, TegraSocId::T234);
        // T264 (Thor)
        let t264 = tegra_soc_profile_for_boot0(0x0000_2640).unwrap();
        assert_eq!(t264.soc_id, TegraSocId::T264);
        assert_eq!(t264.mmu_format, MmuFormat::Ver3);
        assert!(!t264.gsp_default);
        assert!(tegra_soc_profile_for_boot0(0x0000_0000).is_none());
    }
}
