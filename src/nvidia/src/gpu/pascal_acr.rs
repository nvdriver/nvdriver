//! Pascal (`GP102`..`GP108`) ACR WPR image inputs from the linux-firmware
//! LSFW files.
//!
//! The original `gp102_acr` behaves like nouveau's: the HS ACR image (bundle
//! `0x1143150`, tags `0x23`/`0x18`) runs on SEC2, authenticates the FECS and
//! GPCCS images in the protected region and writes the `NV_PFB_PRI_MMU_WPR_*`
//! registers. Each client is the `fecs_bl`/`fecs_inst`/`fecs_data` triple
//! laid out by `nvkm_acr_lsfw_load_bl_inst_data_sig`:
//!
//! * `bootloader_size = ALIGN(bl_desc.code_size, 256)`,
//! * `bootloader_imem_offset = bl_desc.start_tag << 8`,
//! * `app_start_offset = bootloader_size`,
//! * `app_resident_code_size = ALIGN(inst.size, 256)` at offset 0,
//! * `app_resident_data_size = ALIGN(data.size, 256)` after the code.
//!
//! The image is `bootloader || inst || data`, each section zero-padded. The
//! 84-byte boot descriptor is not part of the image: `wpr_blob::compose`
//! writes it into the 256-byte slot after the image, with the WPR-relative
//! `flcn_bl_dmem_desc_v1` values (DMA index `UCODE`).
use super::lsf_entry::{Loader, Policy};
use super::lsf_image::Error as SignatureError;
use nv_rs_abi::NvStatus;

/// `FALCON_DMAIDX_UCODE`: the boot descriptor's bases are WPR offsets.
pub const DMA_CONTEXT: u32 = 0;

pub const FECS: u32 = 2;
pub const GPCCS: u32 = 3;

/// Zero `bytes` without the compiler's `memset` (the kernel module gate
/// forbids that symbol). `black_box` keeps the fill from being recognized as
/// the library call, the pattern `wpr_blob` already uses.
pub fn zero(bytes: &mut [u8]) {
    for byte in bytes.iter_mut() {
        *byte = core::hint::black_box(0u8);
    }
}

/// The `nvfw_bin_hdr`-shaped header of `fecs_bl.bin`/`gpccs_bl.bin` (the
/// magic is the boot-loader container's `0x3b1d14f0`, not `0x10de`). Only the
/// header and code are read; the trailing data section is not part of the
/// image the ACR copies.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Bl<'a> {
    pub start_tag: u32,
    pub code: &'a [u8],
}

fn word(bytes: &[u8], offset: usize) -> Option<u32> {
    let word = bytes.get(offset..offset + 4)?;
    Some(u32::from_le_bytes([word[0], word[1], word[2], word[3]]))
}

fn align256(bytes: usize) -> Option<u32> {
    u32::try_from(bytes)
        .ok()?
        .checked_add(255)
        .map(|n| n & !255)
}

impl<'a> Bl<'a> {
    /// Parse `fecs_bl.bin`: header offset at `+0x0c`, code at `+0x10`, the
    /// `nvfw_bl_desc` at the header offset.
    pub fn parse(bytes: &'a [u8]) -> Option<Self> {
        let header_offset = word(bytes, 0x0c)? as usize;
        let data_offset = word(bytes, 0x10)? as usize;
        let start_tag = word(bytes, header_offset)?;
        let code_offset = word(bytes, header_offset + 8)? as usize;
        let code_size = word(bytes, header_offset + 0x0c)? as usize;
        let start = data_offset.checked_add(code_offset)?;
        let code = bytes.get(start..start.checked_add(code_size)?)?;
        Some(Self { start_tag, code })
    }

    /// The `Loader` fields `lsf_entry::Entry::from_loader` reads, with the
    /// image bytes of `inst` and `data` appended after the boot loader.
    pub fn loader(self, inst: &[u8], data: &[u8]) -> Option<Loader> {
        let bootloader_size = align256(self.code.len())?;
        let code_size = align256(inst.len())?;
        let data_size = align256(data.len())?;
        Some(Loader {
            bootloader_size,
            bootloader_imem_offset: self.start_tag.checked_shl(8)?,
            app_start: bootloader_size,
            app_size: code_size.checked_add(data_size)?,
            app_entry: 0,
            code_offset: 0,
            code_size,
            data_offset: code_size,
            data_size,
        })
    }
}

/// Assemble one LSFW image (`bl || inst || data`) into `out`, zero-padded to
/// the 4 KiB the caller supplies. Returns the image bytes and loader fields.
pub fn assemble<'a>(
    bl: &'a [u8],
    inst: &[u8],
    data: &[u8],
    out: &'a mut [u8],
) -> Option<(u32, Loader)> {
    let bl = Bl::parse(bl)?;
    let loader = bl.loader(inst, data)?;
    let total = loader
        .bootloader_size
        .checked_add(loader.app_size)?;
    let out = out.get_mut(..total as usize)?;
    zero(out);
    let boot = loader.bootloader_size as usize;
    let code = loader.code_size as usize;
    copy_into(out, bl.code);
    copy_into(&mut out[boot..], inst);
    copy_into(&mut out[boot + code..], data);
    Some((total, loader))
}

/// Byte copy that LLVM cannot turn into a `memcpy` call (the kernel-module
/// gate forbids GOT relocations for `memcpy`). `out` is at least as long as
/// the source prefix, as the zip loops above required.
fn copy_into(out: &mut [u8], source: &[u8]) {
    let count = out.len().min(source.len());
    let mut i = 0usize;
    while i < count {
        let value = core::hint::black_box(source[i]);
        out[i] = core::hint::black_box(value);
        i += 1;
    }
}

/// The policy of a client the SEC2 HS ACR bootstraps itself: bootstrap owner
/// 7 (`SEC2`), no lazy bootstrap. `fecs_sig.bin`/`gpccs_sig.bin` provide the
/// 192-byte `lsf_signature_v1` these headers carry.
pub const POLICY: Policy = Policy {
    bootstrap_owner: super::lsf_entry::BootstrapOwner::Seven,
    // (`gp102_acr_wpr_build`), because the SEC2 OS (the RTOS) bootstraps
    // FECS/GPCCS through `NV_SEC2_ACR_CMD_BOOTSTRAP_FALCON`. Gen 247-250
    // marked the GR clients non-lazy so the HS app would XFER them itself,
    // and the GPCCS code chunk never completed. Gen 251 restores the reference
    // lazy bit: the app halts, the OS starts, and the RTOS bootstraps the
    // host starts the staged FECS/GPCCS).
    falcon_3a2: true,
    owner_513: false,
};

/// Parse one 192-byte signature record, checking the falcon id.
pub fn signature(bytes: &[u8], falcon_id: u32) -> Result<super::lsf_image::Signature<'_>, NvStatus> {
    let signature = super::lsf_image::Signature::parse(bytes).map_err(signature_error)?;
    if signature.falcon_id() != falcon_id {
        return Err(NvStatus(0x1f));
    }
    Ok(signature)
}

fn signature_error(error: SignatureError) -> NvStatus {
    let _ = error;
    NvStatus(0x1f)
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use std::vec;

    fn bl_container(start_tag: u32, code: &[u8]) -> vec::Vec<u8> {
        // `nvfw_bin_hdr` shaped: header at 0x20, data at 0x40.
        let mut bl = vec![0u8; 0x40 + code.len()];
        for (offset, value) in [(0x0c, 0x20u32), (0x10, 0x40u32)] {
            bl[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
        }
        for (offset, value) in [(0, start_tag), (8, 0u32), (0x0c, code.len() as u32)] {
            bl[0x20 + offset..0x24 + offset].copy_from_slice(&value.to_le_bytes());
        }
        bl[0x40..0x40 + code.len()].copy_from_slice(code);
        bl
    }

    #[test]
    fn assemble_places_bootloader_code_and_data_with_256_byte_padding() {
        let code = vec![0xa5u8; 0x100];
        let bl = bl_container(0x5c, &code);
        let inst = vec![0x11u8; 300];
        let data = vec![0x22u8; 100];
        let mut out = vec![0u8; 0x400];
        let (bytes, loader) = assemble(&bl, &inst, &data, &mut out).unwrap();
        assert_eq!(bytes, 0x400);
        assert_eq!(loader.bootloader_size, 0x100);
        assert_eq!(loader.bootloader_imem_offset, 0x5c00);
        assert_eq!(loader.app_start, 0x100);
        assert_eq!(loader.code_size, 0x200);
        assert_eq!(loader.data_offset, 0x200);
        assert_eq!(loader.data_size, 0x100);
        assert_eq!(loader.app_size, 0x300);
        assert_eq!(&out[..0x100], &code[..]);
        assert_eq!(&out[0x100..0x100 + 300], &inst[..]);
        assert!(out[0x100 + 300..0x300].iter().all(|&b| b == 0));
        assert_eq!(&out[0x300..0x300 + 100], &data[..]);
        assert!(out[0x300 + 100..0x400].iter().all(|&b| b == 0));
    }

    #[test]
    fn a_short_buffer_is_refused() {
        let bl = bl_container(0x34, &[0u8; 0x100]);
        let mut out = vec![0u8; 0x100];
        assert!(assemble(&bl, &[0u8; 100], &[0u8; 100], &mut out).is_none());
    }
}
