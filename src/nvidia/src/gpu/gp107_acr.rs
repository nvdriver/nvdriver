// SPDX-License-Identifier: LicenseRef-MITNC-1.1
//! Decode the GP107 HS ACR firmware format and prepare a local load image.
//! Format references: Linux v6.8 Nouveau include/nvfw/{acr,fw,hs}.h,
//! nvkm/falcon/fw.c and nvkm/subdev/acr/gp102.c. This module writes host buffers.

use crate::le::{get, idx};
use core::ops::Range;

/// Why a GP107 ACR firmware image or output buffer was rejected.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
    /// A container, section layout, signature slot, or bootloader is malformed.
    Firmware,
    /// The shadow and protected region arguments are unaligned, non-adjacent,
    /// or too large to encode.
    Region,
    /// A boot-descriptor address is misaligned or its address span overflows.
    Placement,
    /// The output buffer is shorter than the image or not the required length.
    Output,
}

/// A parsed GP107 high-secure ACR image and its SEC2 bootloader.
///
/// Section ranges are byte offsets and byte lengths within the image, not GPU
/// addresses. `bootloader` and `boot_address` describe the code that receives
/// the boot descriptor.
pub struct AcrFirmware<'a> {
    /// Bootloader instruction bytes extracted from the SEC2 bootloader container.
    pub bootloader: &'a [u8],
    /// Falcon instruction-memory byte address where `bootloader` is loaded.
    /// The bootloader container stores this value in 256-byte units.
    pub boot_address: u32,
    non_secure_code: Range<u32>,
    secure_code: Range<u32>,
    dmem: Range<u32>,
    image: &'a [u8],
    signature_offset: usize,
    production: &'a [u8],
    debug: &'a [u8],
    stock_load: bool,
}

/// Raw GP107 OBJACR+0x1f0 assets from NVIDIA driver 580.178.04 bundle 0x1143150.
/// The separate SEC2 bootloader is identical in NVIDIA's tagged bundle and
/// the installed GP107 Linux firmware container.
pub struct StockLoad<'a> {
    /// Firmware image bytes.
    pub image: &'a [u8],
    /// 36-byte load layout: non-secure code offset and size at 0 and 4, DMEM
    /// offset and size at 8 and 12, app count at 16, and secure code offset and
    /// size at 20 and 24.
    pub layout: &'a [u8],
    /// 16-byte production signature.
    pub production: &'a [u8],
    /// 16-byte debug signature.
    pub debug: &'a [u8],
    /// Little-endian u32 offset of the signature slot within `image`.
    pub patch_location: &'a [u8],
    /// Little-endian u32 signature patch index; must be zero.
    pub patch_index: &'a [u8],
}

struct Container<'a> {
    header: &'a [u8],
    image: &'a [u8],
}

fn u32_at(data: &[u8], offset: usize) -> Result<u32, Error> {
    get::u32(data, offset).ok_or(Error::Firmware)
}

fn slice(data: &[u8], at: usize, size: usize) -> Result<&[u8], Error> {
    data.get(at..at.checked_add(size).ok_or(Error::Firmware)?)
        .ok_or(Error::Firmware)
}

fn overlap<T: Ord + Copy>(a: &Range<T>, b: &Range<T>) -> bool {
    a.start < b.end && b.start < a.end
}

fn container(data: &[u8], header_len: usize) -> Result<Container<'_>, Error> {
    if u32_at(data, 0)? != 0x10de
        || u32_at(data, 4)? != 1
        || u32_at(data, 8)? as usize != data.len()
    {
        return Err(Error::Firmware);
    }
    let header_at = u32_at(data, 12)? as usize;
    let image_at = u32_at(data, 16)? as usize;
    let image_len = u32_at(data, 20)? as usize;
    let header = slice(data, header_at, header_len)?;
    let image = slice(data, image_at, image_len)?;
    // Both ends are inside `data`, so neither sum wraps.
    if overlap(
        &(header_at..header_at + header_len),
        &(image_at..image_at + image_len),
    ) {
        return Err(Error::Firmware);
    }
    Ok(Container { header, image })
}

fn segment(start: u32, len: u32, image_len: usize) -> Result<Range<u32>, Error> {
    let end = start.checked_add(len).ok_or(Error::Firmware)?;
    if len == 0 || end as usize > image_len {
        return Err(Error::Firmware);
    }
    Ok(start..end)
}

fn parse_bootloader(data: &[u8]) -> Result<(&[u8], u32), Error> {
    let boot = container(data, 24)?;
    let address = u32_at(boot.header, 0)?
        .checked_mul(256)
        .ok_or(Error::Firmware)?;
    let code_size = u32_at(boot.header, 12)? as usize;
    if code_size == 0 {
        return Err(Error::Firmware);
    }
    let code = slice(boot.image, u32_at(boot.header, 8)? as usize, code_size)?;
    Ok((code, address))
}

/// Validates that the declared code and DMEM sections do not overlap and that
/// the rounded secure-code span used by the boot descriptor fits the image.
fn validate_sections(
    non_secure_code: &Range<u32>,
    secure_code: &Range<u32>,
    dmem: &Range<u32>,
    signature_offset: usize,
    image_len: usize,
) -> Result<(), Error> {
    let secure_start = secure_code
        .start
        .checked_next_multiple_of(0x100)
        .ok_or(Error::Firmware)?;
    let secure_size = secure_code.end - secure_code.start;
    let secure_end = secure_start
        .checked_add(secure_size)
        .ok_or(Error::Firmware)?;
    if secure_end as usize > image_len {
        return Err(Error::Firmware);
    }
    let secure_span = secure_start..secure_end;
    if overlap(non_secure_code, dmem)
        || overlap(non_secure_code, &secure_span)
        || overlap(dmem, &secure_span)
        || signature_offset < dmem.start as usize
        || signature_offset.checked_add(16).ok_or(Error::Firmware)? > dmem.end as usize
    {
        return Err(Error::Firmware);
    }
    Ok(())
}

impl<'a> AcrFirmware<'a> {
    /// Parses a GP107 high-secure ACR ucode container and its SEC2 bootloader
    /// container.
    ///
    /// Each container header and image must not overlap. The load layout must
    /// declare exactly one application, both signatures must be 16 bytes, the
    /// signature patch index must be zero, and the signature slot must lie
    /// inside DMEM. The non-secure, secure, and DMEM spans must not overlap, and
    /// the secure span rounded up to a 256-byte start must fit in the image.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Firmware`] if either container, the load layout, the
    /// signatures, or the patch index is malformed, or if any section or
    /// signature span is out of bounds or overlaps another.
    pub fn parse(ucode: &'a [u8], bootloader: &'a [u8]) -> Result<Self, Error> {
        let (bootloader, boot_address) = parse_bootloader(bootloader)?;
        let code = container(ucode, 32)?;
        let load = slice(
            ucode,
            u32_at(code.header, 24)? as usize,
            u32_at(code.header, 28)? as usize,
        )?;
        let apps = u32_at(load, 16)? as usize;
        if apps != 1
            || u32_at(code.header, 4)? != 16
            || u32_at(code.header, 12)? != 16
            || u32_at(ucode, u32_at(code.header, 20)? as usize)? != 0
        {
            return Err(Error::Firmware);
        }
        let non_secure_code = segment(u32_at(load, 0)?, u32_at(load, 4)?, code.image.len())?;
        let secure_code = segment(u32_at(load, 20)?, u32_at(load, 24)?, code.image.len())?;
        let dmem = segment(u32_at(load, 8)?, u32_at(load, 12)?, code.image.len())?;
        let signature = |offset| slice(ucode, u32_at(code.header, offset)? as usize, 16);
        let signature_offset = u32_at(ucode, u32_at(code.header, 16)? as usize)? as usize;
        validate_sections(
            &non_secure_code,
            &secure_code,
            &dmem,
            signature_offset,
            code.image.len(),
        )?;
        Ok(Self {
            bootloader,
            boot_address,
            non_secure_code,
            secure_code,
            dmem,
            image: code.image,
            signature_offset,
            production: signature(8)?,
            debug: signature(0)?,
            stock_load: false,
        })
    }

    /// Decode NVIDIA's raw tagged high-security image with the shared GP107 Linux
    /// SEC2 bootloader container. Region and signature preparation then use
    /// the same code as the legacy Linux image; stock loads differ in the
    /// 0x54-byte boot descriptor length and the `0xc` word at descriptor
    /// offset 0x22c.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Firmware`] if the layout, signatures, or patch words
    /// have the wrong length, the app count is not one, the patch index is
    /// nonzero, the bootloader is malformed, or any section or signature span
    /// is out of bounds or overlaps another.
    #[inline(never)]
    pub fn parse_stock_load(load: &StockLoad<'a>, bootloader: &'a [u8]) -> Result<Self, Error> {
        if load.layout.len() != 36
            || load.production.len() != 16
            || load.debug.len() != 16
            || load.patch_location.len() != 4
            || load.patch_index.len() != 4
            || u32_at(load.layout, 16)? != 1
            || u32_at(load.patch_index, 0)? != 0
        {
            return Err(Error::Firmware);
        }
        let part = |offset, length| {
            segment(
                u32_at(load.layout, offset)?,
                u32_at(load.layout, length)?,
                load.image.len(),
            )
        };
        let non_secure_code = part(0, 4)?;
        let secure_code = part(20, 24)?;
        let dmem = part(8, 12)?;
        let signature_offset = u32_at(load.patch_location, 0)? as usize;
        validate_sections(
            &non_secure_code,
            &secure_code,
            &dmem,
            signature_offset,
            load.image.len(),
        )?;
        let (bootloader, boot_address) = parse_bootloader(bootloader)?;
        Ok(Self {
            bootloader,
            boot_address,
            non_secure_code,
            secure_code,
            dmem,
            image: load.image,
            signature_offset,
            production: load.production,
            debug: load.debug,
            stock_load: true,
        })
    }

    /// Byte range of non-secure code within the firmware image.
    pub fn non_secure_code(&self) -> Range<u32> {
        self.non_secure_code.clone()
    }

    /// Byte range of secure code within the firmware image. The boot descriptor
    /// rounds the start up to a 256-byte boundary but keeps this byte length.
    pub fn secure_code(&self) -> Range<u32> {
        self.secure_code.clone()
    }

    /// Byte range of DMEM data within the firmware image.
    pub fn dmem(&self) -> Range<u32> {
        self.dmem.clone()
    }

    /// Size in bytes of the firmware image.
    pub fn image_size(&self) -> usize {
        self.image.len()
    }

    /// Prepares the ACR *load* image with the actual GPU addresses.
    ///
    /// `shadow` and `protected` are GPU virtual byte addresses and `size` is a
    /// byte length. All three must be 256 KiB (0x40000) aligned, `size` must be
    /// nonzero, and `protected` must equal `shadow + size` so the shadow and
    /// protected regions are adjacent. The protected end address must also fit
    /// in a 32-bit count of 256-byte units.
    ///
    /// `output` may be larger than [`Self::image_size`]; only the first
    /// `image_size()` bytes are used, and bytes beyond them are left untouched.
    /// The call copies the whole image into `output[..image_size()]`, replaces
    /// the signature at `signature_offset` with the selected production or
    /// debug signature, and writes the descriptor words at `dmem.start + 0x210`,
    /// `+0x21c`, `+0x220`, `+0x224`, `+0x228`, `+0x22c`, `+0x230`, `+0x234`, and
    /// `+0x238` (the word at `+0x22c` is `0xc` for a stock load and `0xf`
    /// otherwise; other bytes in the descriptor span keep the image contents).
    /// The region descriptor belongs to writable firmware data. No payload is
    /// executed until a hardware backend binds and starts the bootloader.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Region`] for a zero size, an unaligned or non-adjacent
    /// shadow/protected placement, or an unencodable end address.
    /// Returns [`Error::Firmware`] if the descriptor does not fit inside DMEM or
    /// its fields overlap the signature slot.
    /// Returns [`Error::Output`] if `output` is shorter than `image_size()`.
    pub fn prepare_load(
        &self,
        shadow: u64,
        protected: u64,
        size: u32,
        debug_device: bool,
        output: &mut [u8],
    ) -> Result<(), Error> {
        const ALIGNMENT: u64 = 0x40000;
        let end = protected
            .checked_add(u64::from(size))
            .ok_or(Error::Region)?;
        if size == 0
            || (shadow | protected | u64::from(size)) & (ALIGNMENT - 1) != 0
            || shadow.checked_add(u64::from(size)) != Some(protected)
            || end >> 8 > u64::from(u32::MAX)
        {
            return Err(Error::Region);
        }
        let offset = self.dmem.start as usize;
        let descriptor_end = offset.checked_add(0x278).ok_or(Error::Firmware)?;
        if descriptor_end > self.dmem.end as usize {
            return Err(Error::Firmware);
        }
        let fields = [
            (0x210, 1),
            (0x21c, 2),
            (0x220, (protected >> 8) as u32),
            (0x224, (end >> 8) as u32),
            (0x228, 1),
            (0x22c, if self.stock_load { 0xc } else { 0xf }),
            (0x230, 0xc),
            (0x234, 2),
            (0x238, (shadow >> 8) as u32),
        ];
        let signature_end = self.signature_offset + self.production.len();
        if fields.iter().any(|&(field, _)| {
            let start = offset + field;
            self.signature_offset < start + 4 && start < signature_end
        }) {
            return Err(Error::Firmware);
        }
        let output = self.copy_signed_image(debug_device, output)?;
        let descriptor = &mut output[offset..descriptor_end];
        for (offset, value) in fields {
            idx::put_u32(descriptor, offset, value);
        }
        Ok(())
    }
    /// Copies an unmodified ACR unload payload and installs its selected signature.
    ///
    /// `output` may be larger than [`Self::image_size`]. The call overwrites
    /// exactly `output[..image_size()]` with the image and replaces the
    /// signature at `signature_offset` with the production or debug signature
    /// selected by `debug_device`; bytes beyond `image_size()` are untouched.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Output`] if `output` is shorter than `image_size()`.
    pub fn prepare_unload(&self, debug_device: bool, output: &mut [u8]) -> Result<(), Error> {
        self.copy_signed_image(debug_device, output).map(|_| ())
    }

    fn copy_signed_image<'b>(
        &self,
        debug_device: bool,
        output: &'b mut [u8],
    ) -> Result<&'b mut [u8], Error> {
        let output = output.get_mut(..self.image.len()).ok_or(Error::Output)?;
        idx::copy(output, self.image);
        let signature = if debug_device {
            self.debug
        } else {
            self.production
        };
        idx::copy(
            &mut output[self.signature_offset..self.signature_offset + signature.len()],
            signature,
        );
        Ok(output)
    }

    /// Length in bytes of the packed v1 Falcon boot descriptor: `0x54` for a
    /// stock load and `0x4c` for a legacy Linux load.
    pub const fn boot_descriptor_bytes(&self) -> usize {
        if self.stock_load {
            0x54
        } else {
            0x4c
        }
    }

    /// Packs the v1 Falcon bootloader DMEM record, interpreted by the signed
    /// bootloader.
    ///
    /// `image_address` is a GPU virtual byte address that must be 256-byte
    /// aligned, with `image_address + image_size()` not overflowing `u64`. The
    /// two DMA addresses use the bound GPU virtual address space. The descriptor
    /// records the non-secure code start and byte length, the secure-code start
    /// rounded up to a 256-byte boundary with its original byte length, and the
    /// DMEM byte length. The rounded secure span must fit within the image.
    ///
    /// `output` must be exactly [`Self::boot_descriptor_bytes`] bytes long;
    /// larger buffers are rejected with [`Error::Output`]. Every byte of
    /// `output` is overwritten: it is zero-filled and then the little-endian
    /// words at offsets 32, 36, 40, 44, 48, 52, 56, 64, 68, and 72 are written;
    /// all other bytes, including 76..84 of a stock `0x54` descriptor, stay zero.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Output`] unless `output` has exactly
    /// `boot_descriptor_bytes()` bytes.
    /// Returns [`Error::Placement`] if `image_address` is not 256-byte aligned,
    /// the image span overflows `u64`, or the data address overflows.
    /// Returns [`Error::Firmware`] if the rounded secure-code span does not fit
    /// within the image.
    pub fn boot_descriptor(&self, image_address: u64, output: &mut [u8]) -> Result<(), Error> {
        if output.len() != self.boot_descriptor_bytes() {
            return Err(Error::Output);
        }
        if image_address & 0xff != 0
            || image_address
                .checked_add(self.image_size() as u64)
                .is_none()
        {
            return Err(Error::Placement);
        }
        let data_address = image_address
            .checked_add(u64::from(self.dmem.start))
            .ok_or(Error::Placement)?;
        let secure_offset = self
            .secure_code
            .start
            .checked_next_multiple_of(0x100)
            .ok_or(Error::Firmware)?;
        let secure_size = self.secure_code.end - self.secure_code.start;
        // The boot descriptor uses the rounded offset with the original byte
        // count. The ROM range check alone does not cover that encoded span.
        if secure_offset
            .checked_add(secure_size)
            .is_none_or(|end| end as usize > self.image_size())
        {
            return Err(Error::Firmware);
        }
        idx::zero(output);
        for (offset, value) in [
            (32, 1),
            (36, image_address as u32),
            (40, (image_address >> 32) as u32),
            (44, self.non_secure_code.start),
            (48, self.non_secure_code.end - self.non_secure_code.start),
            (52, secure_offset),
            (56, secure_size),
            (64, data_address as u32),
            (68, (data_address >> 32) as u32),
            (72, self.dmem.end - self.dmem.start),
        ] {
            idx::put_u32(output, offset, value);
        }
        Ok(())
    }
}

/// The two graphics processors GP107 asks SEC2 to bootstrap.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GraphicsFalcon {
    Fecs,
    Gpccs,
}

impl GraphicsFalcon {
    fn id(self) -> u32 {
        match self {
            Self::Fecs => 2,
            Self::Gpccs => 3,
        }
    }
}

/// Why a bootstrap reply from SEC2 was rejected.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BootstrapReplyError {
    /// The reply length, header, sequence, or Falcon ID did not match, or a
    /// required zero byte was nonzero.
    UnexpectedReply,
    /// SEC2 reported a nonzero firmware status.
    Firmware(u32),
}

/// The GP107 SEC2 queue owns the lifetime of this sequence ID. The command
/// requests a reset and an interrupt on completion. Wire format reference:
/// Nouveau Linux v6.8 include/nvfw/sec2.h and nvkm/falcon/cmdq.c.
///
/// Kept next to the GP107 SEC2 transport rather than sharing `gp104_sec2.rs`:
/// the two chips have different ring-boundary/minimum-size policies (see
/// `gp107_sec2.rs`), and this module's error/sequence types are GP107-specific.
pub fn bootstrap_command(falcon: GraphicsFalcon, sequence: u8) -> [u8; 16] {
    let mut command = [0; 16];
    idx::copy(&mut command[..4], &[8, 16, 3, sequence]);
    idx::put_u32(&mut command, 12, falcon.id());
    command
}

/// A reply is accepted only for the outstanding sequence and requested Falcon.
///
/// # Errors
///
/// Returns [`BootstrapReplyError::UnexpectedReply`] if the reply is not 16
/// bytes or has the wrong header, sequence, or Falcon ID, or a required zero
/// byte is nonzero, and [`BootstrapReplyError::Firmware`] if SEC2 reports a
/// nonzero status.
pub fn check_bootstrap_reply(
    reply: &[u8],
    falcon: GraphicsFalcon,
    sequence: u8,
) -> Result<(), BootstrapReplyError> {
    let bad = BootstrapReplyError::UnexpectedReply;
    if reply.len() != 16
        || reply[0] != 8
        || reply[1] != 16
        || reply[3] != sequence
        || reply[4] != 0
        || u32_at(reply, 12).map_err(|_| bad)? != falcon.id()
    {
        return Err(bad);
    }
    match u32_at(reply, 8).map_err(|_| bad)? {
        0 => Ok(()),
        status => Err(BootstrapReplyError::Firmware(status)),
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use std::vec;

    /// Builds minimal valid GP107 ACR containers.
    ///
    /// Bootloader (64 bytes):
    ///   [0..24] container header: vendor=0x10de, v1, total=64,
    ///           hdr_off=24, img_off=48, img_len=16
    ///   [24..48] boot header: page=0x10 (-> boot_address=0x1000),
    ///            bl_off=0, bl_len=16
    ///   [48..64] boot image content (0xAA x16)
    ///
    /// Ucode (124 header region + 2048 image = 2172 bytes):
    ///   [0..24]   container header: vendor=0x10de, v1, total=2172,
    ///             hdr_off=24, img_off=124, img_len=2048
    ///   [24..56]  code header: ch[0]=108 (dbg_sig_base), ch[4]=16,
    ///             ch[8]=92 (prod_sig_base), ch[12]=16, ch[16]=84 (so_ptr),
    ///             ch[20]=88 (idx_ptr), ch[24]=56 (load_off), ch[28]=28 (load_len)
    ///   [56..84]  load descriptor: ns=[0,512), dmem=[512,1536), apps=1,
    ///             secure=[1536,2048)
    ///   [84..88]  signature_offset = 1000  (inside dmem 512..1536)
    ///   [88..92]  index = 0
    ///   [92..108] production signature (0xBB x16)
    ///   [108..124] debug signature (0xCC x16)
    ///   [124..2172] code image: byte[i] = i & 0xff
    fn fixture() -> (std::vec::Vec<u8>, std::vec::Vec<u8>) {
        const UC_IMG: usize = 2048;
        const UC_TOTAL: usize = 124 + UC_IMG;

        let mut bl = vec![0u8; 64];
        bl[0..4].copy_from_slice(&0x10deu32.to_le_bytes());
        bl[4..8].copy_from_slice(&1u32.to_le_bytes());
        bl[8..12].copy_from_slice(&64u32.to_le_bytes());
        bl[12..16].copy_from_slice(&24u32.to_le_bytes());
        bl[16..20].copy_from_slice(&48u32.to_le_bytes());
        bl[20..24].copy_from_slice(&16u32.to_le_bytes());
        bl[24..28].copy_from_slice(&0x10u32.to_le_bytes());
        bl[32..36].copy_from_slice(&0u32.to_le_bytes());
        bl[36..40].copy_from_slice(&16u32.to_le_bytes());
        bl[48..].fill(0xAA);

        let mut uc = vec![0u8; UC_TOTAL];
        uc[0..4].copy_from_slice(&0x10deu32.to_le_bytes());
        uc[4..8].copy_from_slice(&1u32.to_le_bytes());
        uc[8..12].copy_from_slice(&(UC_TOTAL as u32).to_le_bytes());
        uc[12..16].copy_from_slice(&24u32.to_le_bytes());
        uc[16..20].copy_from_slice(&124u32.to_le_bytes());
        uc[20..24].copy_from_slice(&(UC_IMG as u32).to_le_bytes());
        // code header (32 bytes at offset 24)
        uc[24..28].copy_from_slice(&108u32.to_le_bytes());
        uc[28..32].copy_from_slice(&16u32.to_le_bytes());
        uc[32..36].copy_from_slice(&92u32.to_le_bytes());
        uc[36..40].copy_from_slice(&16u32.to_le_bytes());
        uc[40..44].copy_from_slice(&84u32.to_le_bytes());
        uc[44..48].copy_from_slice(&88u32.to_le_bytes());
        uc[48..52].copy_from_slice(&56u32.to_le_bytes());
        uc[52..56].copy_from_slice(&28u32.to_le_bytes());
        // load descriptor (28 bytes at offset 56)
        uc[56..60].copy_from_slice(&0u32.to_le_bytes());
        uc[60..64].copy_from_slice(&512u32.to_le_bytes());
        uc[64..68].copy_from_slice(&512u32.to_le_bytes());
        uc[68..72].copy_from_slice(&1024u32.to_le_bytes());
        uc[72..76].copy_from_slice(&1u32.to_le_bytes());
        uc[76..80].copy_from_slice(&1536u32.to_le_bytes());
        uc[80..84].copy_from_slice(&512u32.to_le_bytes());
        // signature_offset (inside dmem 512..1536: 1000+16=1016<=1536)
        uc[84..88].copy_from_slice(&1000u32.to_le_bytes());
        // index = 0
        uc[88..92].copy_from_slice(&0u32.to_le_bytes());
        uc[92..108].fill(0xBB);
        uc[108..124].fill(0xCC);
        for (i, b) in uc[124..].iter_mut().enumerate() {
            *b = (i & 0xff) as u8;
        }
        (uc, bl)
    }

    // ------------------------------------------------------------------ 1
    /// Container header magic must be 0x10de; both containers are checked.
    #[test]
    fn parse_rejects_wrong_container_vendor() {
        let (mut uc, bl) = fixture();
        uc[0] = 0xAD;
        uc[1] = 0xDE;
        assert_eq!(AcrFirmware::parse(&uc, &bl).err(), Some(Error::Firmware));

        let (uc, mut bl) = fixture();
        bl[0] = 0x00;
        bl[1] = 0x00;
        assert_eq!(AcrFirmware::parse(&uc, &bl).err(), Some(Error::Firmware));
    }

    // ------------------------------------------------------------------ 2
    /// A segment whose declared end exceeds the image buffer is rejected.
    #[test]
    fn parse_rejects_segment_exceeding_image() {
        // ns_code len at uc[60..64] = 512; widen to 9999 so 0+9999 > UC_IMG(2048)
        let (mut uc, bl) = fixture();
        uc[60..64].copy_from_slice(&9999u32.to_le_bytes());
        assert_eq!(AcrFirmware::parse(&uc, &bl).err(), Some(Error::Firmware));
    }

    // ------------------------------------------------------------------ 3
    /// signature_offset must lie within the dmem range [dmem.start, dmem.end-16].
    #[test]
    fn parse_rejects_signature_outside_dmem() {
        // Place it after dmem.end (1536): uc[84..88] is signature_offset
        let (mut uc, bl) = fixture();
        uc[84..88].copy_from_slice(&2000u32.to_le_bytes());
        assert_eq!(AcrFirmware::parse(&uc, &bl).err(), Some(Error::Firmware));

        // Place it before dmem.start (512)
        let (mut uc, bl) = fixture();
        uc[84..88].copy_from_slice(&511u32.to_le_bytes());
        assert_eq!(AcrFirmware::parse(&uc, &bl).err(), Some(Error::Firmware));
    }

    // ------------------------------------------------------------------ 4
    /// prepare_load rejects a region that violates alignment or geometry.
    #[test]
    fn prepare_load_rejects_unaligned_region() {
        let (uc, bl) = fixture();
        let fw = AcrFirmware::parse(&uc, &bl).expect("fixture must parse");
        let mut out = vec![0u8; fw.image_size()];
        assert_eq!(
            fw.prepare_load(0x1234, 0x41234, 0x40000, false, &mut out),
            Err(Error::Region),
            "shadow not 0x40000-aligned"
        );
        assert_eq!(
            fw.prepare_load(0, 0x40000, 0x1234, false, &mut out),
            Err(Error::Region),
            "size not 0x40000-aligned"
        );
        assert_eq!(
            fw.prepare_load(0, 0x80000, 0x40000, false, &mut out),
            Err(Error::Region),
            "shadow + size != protected"
        );
        assert_eq!(
            fw.prepare_load(0, 0, 0, false, &mut out),
            Err(Error::Region),
            "size == 0"
        );
    }

    // ------------------------------------------------------------------ 5
    /// prepare_load installs the region descriptor and production signature.
    #[test]
    fn prepare_load_writes_the_region_descriptor() {
        let (uc, bl) = fixture();
        let fw = AcrFirmware::parse(&uc, &bl).expect("fixture must parse");
        let shadow: u64 = 0;
        let protected: u64 = 0x40000;
        let size: u32 = 0x40000;
        let mut out = vec![0u8; fw.image_size()];
        fw.prepare_load(shadow, protected, size, false, &mut out)
            .expect("aligned region must be accepted");
        let base = fw.dmem().start as usize; // 512
        let field = |off: usize| -> u32 {
            u32::from_le_bytes(out[base + off..base + off + 4].try_into().unwrap())
        };
        assert_eq!(field(0x210), 1, "app count at dmem+0x210");
        assert_eq!(field(0x21c), 2, "version at dmem+0x21c");
        assert_eq!(
            field(0x220),
            (protected >> 8) as u32,
            "protected>>8 at dmem+0x220"
        );
        assert_eq!(
            field(0x224),
            ((protected + u64::from(size)) >> 8) as u32,
            "end>>8 at dmem+0x224"
        );
        assert_eq!(
            field(0x238),
            (shadow >> 8) as u32,
            "shadow>>8 at dmem+0x238"
        );
        // Production signature (0xBB) placed at signature_offset = 1000
        assert_eq!(
            &out[1000..1016],
            &[0xBBu8; 16],
            "production signature in output"
        );
        // Debug bytes must NOT appear at the signature position
        assert!(
            !out[1000..1016].contains(&0xCC),
            "debug signature must not overwrite production in non-debug mode"
        );
    }

    // ------------------------------------------------------------------ 6
    /// boot_descriptor encodes the correct fields and rejects misalignment.
    #[test]
    fn boot_descriptor_encodes_the_image_window() {
        let (uc, bl) = fixture();
        let fw = AcrFirmware::parse(&uc, &bl).expect("fixture must parse");
        let mut desc = [0u8; 76];
        assert_eq!(
            fw.boot_descriptor(0x1001, &mut desc),
            Err(Error::Placement),
            "image_address must be 256-byte aligned"
        );
        let addr: u64 = 0x1000;
        fw.boot_descriptor(addr, &mut desc)
            .expect("aligned address must be accepted");
        let w = |off: usize| -> u32 { u32::from_le_bytes(desc[off..off + 4].try_into().unwrap()) };
        assert_eq!(w(32), 1, "app count = 1 at byte offset 32");
        assert_eq!(w(36), addr as u32, "image_address low");
        assert_eq!(w(40), (addr >> 32) as u32, "image_address high");
        assert_eq!(w(44), fw.non_secure_code().start, "ns_code start");
        assert_eq!(
            w(48),
            fw.non_secure_code().end - fw.non_secure_code().start,
            "ns_code size"
        );
        assert_eq!(w(52), 1536, "secure_offset (already 256-aligned)");
        assert_eq!(
            w(56),
            fw.secure_code().end - fw.secure_code().start,
            "secure_size"
        );
        assert_eq!(w(64), 0x1200, "data_address low = addr + dmem.start");
        assert_eq!(w(68), 0, "data_address high");
        assert_eq!(
            w(72),
            fw.dmem().end - fw.dmem().start,
            "dmem size at offset 72"
        );
    }

    // ------------------------------------------------------------------ original
    #[test]
    fn gp107_sec2_checks_falcon_sequence_and_status() {
        for (falcon, id) in [(GraphicsFalcon::Fecs, 2), (GraphicsFalcon::Gpccs, 3)] {
            assert_eq!(
                bootstrap_command(falcon, 11),
                [8, 16, 3, 11, 0, 0, 0, 0, 0, 0, 0, 0, id, 0, 0, 0]
            );
            let mut reply = [8, 16, 0, 11, 0, 0, 0, 0, 0, 0, 0, 0, id, 0, 0, 0];
            assert_eq!(check_bootstrap_reply(&reply, falcon, 11), Ok(()));
            assert_eq!(
                check_bootstrap_reply(&reply, falcon, 12),
                Err(BootstrapReplyError::UnexpectedReply)
            );
            reply[8] = 5;
            assert_eq!(
                check_bootstrap_reply(&reply, falcon, 11),
                Err(BootstrapReplyError::Firmware(5))
            );
            reply[12] ^= 1;
            assert_eq!(
                check_bootstrap_reply(&reply, falcon, 11),
                Err(BootstrapReplyError::UnexpectedReply)
            );
        }
    }

    // ------------------------------------------------------------------------ 7
    /// parse rejects overlapping non_secure_code and dmem segments.
    #[test]
    fn parse_rejects_overlapping_non_secure_code_and_dmem() {
        let (mut uc, bl) = fixture();
        // Expand non_secure_code length so it overlaps dmem (512..1536).
        // load[4] is at uc[60..64]; change len from 512 to 1536 → non_secure 0..1536
        uc[60..64].copy_from_slice(&1536u32.to_le_bytes());
        // non_secure=0..1536 overlaps dmem=512..1536 → must reject
        assert_eq!(
            AcrFirmware::parse(&uc, &bl).err(),
            Some(Error::Firmware),
            "pairwise overlap between non_secure_code and dmem must be rejected"
        );
    }

    // ------------------------------------------------------------------------ 8
    /// prepare_load rejects a dmem too short for the full v1 region descriptor (0x278).
    #[test]
    fn prepare_load_rejects_dmem_shorter_than_descriptor_v1() {
        let (mut uc, bl) = fixture();
        // Shrink dmem len from 1024 to 576 → dmem = 512..1088 (0x240 bytes)
        // load[12] is at uc[68..72]
        uc[68..72].copy_from_slice(&576u32.to_le_bytes());
        // Move secure_code.start to avoid overlap: start=1200 len=256 → 1200..1456 (inside 2048)
        // load[20] is at uc[76..80]; load[24] is at uc[80..84]
        uc[76..80].copy_from_slice(&1200u32.to_le_bytes());
        uc[80..84].copy_from_slice(&256u32.to_le_bytes());
        // Move signature_offset to fit in the smaller dmem (must be in 512..1088)
        // signature_offset is at uc[84..88] (read via code.header[16]=84)
        uc[84..88].copy_from_slice(&600u32.to_le_bytes());
        // Move prod/debug sig bases to fit: code.header[8]=92 → prod index at uc[92]
        // code.header[0]=108 → debug index at uc[108]
        // With index=0: base=92 for prod, base=108 for debug. uc[92..108] = prod, uc[108..124] = debug.
        // These are within header area (before image starts at 124). OK, but let me leave as-is.
        let fw = AcrFirmware::parse(&uc, &bl).expect("fixture must parse with 576-byte dmem");
        let mut out = vec![0u8; fw.image_size()];
        // dmem = 512..1088; descriptor_end = 512 + 0x278 = 1144 > 1088 → reject
        assert_eq!(
            fw.prepare_load(0, 0x40000, 0x40000, false, &mut out).err(),
            Some(Error::Firmware),
            "dmem shorter than 0x278 v1 descriptor must be rejected"
        );
    }

    // ------------------------------------------------------------------------ 9
    /// boot_descriptor rejects when image_address + image_size() overflows u64.
    #[test]
    fn boot_descriptor_rejects_image_span_overflow() {
        let (uc, bl) = fixture();
        let fw = AcrFirmware::parse(&uc, &bl).expect("fixture must parse");
        let mut desc = [0u8; 76];
        // dmem.start = 512 (0x200); data_address = 0xffff_ffff_ffff_fc00 + 0x200 = no overflow.
        // But image_size() = 2048 (0x800); image_address + 0x800 overflows.
        assert_eq!(
            fw.boot_descriptor(0xffff_ffff_ffff_fc00, &mut desc).err(),
            Some(Error::Placement),
            "image_address + image_size() overflowing u64 must be rejected"
        );
    }

    // ------------------------------------------------------------------------ 10
    /// parse rejects when the rounded secure segment (start rounded up to 0x100, measured with
    /// its original length as `boot_descriptor` encodes it) spills into dmem even though the
    /// unshifted end (`secure_code.end`) alone would not overlap it.
    #[test]
    fn parse_rejects_rounded_secure_tail_overlapping_dmem() {
        let (mut uc, bl) = fixture();
        uc[60..64].copy_from_slice(&384u32.to_le_bytes()); // non_secure = 0..384
        uc[64..68].copy_from_slice(&900u32.to_le_bytes()); // dmem start 900
        uc[68..72].copy_from_slice(&500u32.to_le_bytes()); // dmem 900..1400
        uc[76..80].copy_from_slice(&384u32.to_le_bytes()); // secure start 384 -> rounded 512
        uc[80..84].copy_from_slice(&512u32.to_le_bytes()); // secure len 512 -> measured 512..1024
        uc[84..88].copy_from_slice(&1000u32.to_le_bytes()); // signature inside dmem (1000+16<=1400)
                                                            // secure_code.end = 896 does not reach dmem (900..), but the measured tail [896, 1024) does.
        assert_eq!(
            AcrFirmware::parse(&uc, &bl).err(),
            Some(Error::Firmware),
            "rounded secure tail [secure_code.end, rounded_start + len) overlapping dmem must be rejected"
        );
    }

    // ------------------------------------------------------------------------ 11
    /// The measured rounded span ending exactly at dmem.start is still accepted: the boundary is
    /// tight, not over-tightened into rejecting merely-adjacent segments.
    #[test]
    fn parse_accepts_rounded_secure_exactly_adjacent_to_dmem() {
        let (mut uc, bl) = fixture();
        uc[60..64].copy_from_slice(&384u32.to_le_bytes()); // non_secure = 0..384
        uc[64..68].copy_from_slice(&1024u32.to_le_bytes()); // dmem start 1024
        uc[68..72].copy_from_slice(&400u32.to_le_bytes()); // dmem 1024..1424
        uc[76..80].copy_from_slice(&384u32.to_le_bytes()); // secure start 384 -> rounded 512
        uc[80..84].copy_from_slice(&512u32.to_le_bytes()); // secure len 512 -> measured 512..1024
        uc[84..88].copy_from_slice(&1100u32.to_le_bytes()); // signature inside dmem (1100+16<=1424)
        assert!(
            AcrFirmware::parse(&uc, &bl).is_ok(),
            "rounded secure ending exactly at dmem.start (1024) must not count as overlap"
        );
    }
}

#[cfg(test)]
mod parser_tests {
    extern crate std;
    use super::*;
    use std::vec;
    use std::vec::Vec;

    fn set_u32(data: &mut [u8], offset: usize, value: u32) {
        data[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }

    fn word(data: &[u8], offset: usize) -> u32 {
        u32::from_le_bytes(data[offset..offset + 4].try_into().unwrap())
    }

    fn bootloader(code_size: u32) -> Vec<u8> {
        let mut data = vec![0u8; 0x140];
        set_u32(&mut data, 0, 0x10de);
        set_u32(&mut data, 4, 1);
        set_u32(&mut data, 8, 0x140);
        set_u32(&mut data, 12, 0x20);
        set_u32(&mut data, 16, 0x40);
        set_u32(&mut data, 20, 0x100);
        set_u32(&mut data, 0x20, 0x10);
        set_u32(&mut data, 0x28, 0);
        set_u32(&mut data, 0x2c, code_size);
        data[0x40..0x140].fill(0xcc);
        data
    }

    fn ucode(
        non_secure: (u32, u32),
        secure: (u32, u32),
        dmem: (u32, u32),
        signature_offset: u32,
    ) -> Vec<u8> {
        let mut data = vec![0u8; 0x800];
        set_u32(&mut data, 0, 0x10de);
        set_u32(&mut data, 4, 1);
        set_u32(&mut data, 8, 0x800);
        set_u32(&mut data, 12, 0x20);
        set_u32(&mut data, 16, 0x200);
        set_u32(&mut data, 20, 0x600);
        set_u32(&mut data, 0x20, 0x740);
        set_u32(&mut data, 0x24, 16);
        set_u32(&mut data, 0x28, 0x760);
        set_u32(&mut data, 0x2c, 16);
        set_u32(&mut data, 0x30, 0x40);
        set_u32(&mut data, 0x34, 0x44);
        set_u32(&mut data, 0x38, 0x50);
        set_u32(&mut data, 0x3c, 28);
        set_u32(&mut data, 0x40, signature_offset);
        set_u32(&mut data, 0x44, 0);
        set_u32(&mut data, 0x50, non_secure.0);
        set_u32(&mut data, 0x54, non_secure.1);
        set_u32(&mut data, 0x58, dmem.0);
        set_u32(&mut data, 0x5c, dmem.1);
        set_u32(&mut data, 0x60, 1);
        set_u32(&mut data, 0x64, secure.0);
        set_u32(&mut data, 0x68, secure.1);
        data[0x200..0x800].fill(0xa5);
        data[0x740..0x750].fill(0x11);
        data[0x760..0x770].fill(0x22);
        data
    }

    fn layout(non_secure: (u32, u32), secure: (u32, u32), dmem: (u32, u32)) -> Vec<u8> {
        let mut layout = vec![0u8; 36];
        set_u32(&mut layout, 0, non_secure.0);
        set_u32(&mut layout, 4, non_secure.1);
        set_u32(&mut layout, 8, dmem.0);
        set_u32(&mut layout, 12, dmem.1);
        set_u32(&mut layout, 16, 1);
        set_u32(&mut layout, 20, secure.0);
        set_u32(&mut layout, 24, secure.1);
        layout
    }

    fn parse_ucode(
        boot: &[u8],
        non_secure: (u32, u32),
        secure: (u32, u32),
        dmem: (u32, u32),
        signature_offset: u32,
    ) -> Result<(), Error> {
        let data = ucode(non_secure, secure, dmem, signature_offset);
        AcrFirmware::parse(&data, boot).map(|_| ())
    }

    fn parse_stock(
        boot: &[u8],
        non_secure: (u32, u32),
        secure: (u32, u32),
        dmem: (u32, u32),
        signature_offset: u32,
    ) -> Result<(), Error> {
        let image = vec![0xa5; 0x600];
        let layout = layout(non_secure, secure, dmem);
        let production = [0x11; 16];
        let debug = [0x22; 16];
        let patch_location = signature_offset.to_le_bytes();
        let patch_index = 0u32.to_le_bytes();
        let load = StockLoad {
            image: &image,
            layout: &layout,
            production: &production,
            debug: &debug,
            patch_location: &patch_location,
            patch_index: &patch_index,
        };
        AcrFirmware::parse_stock_load(&load, boot).map(|_| ())
    }

    #[test]
    fn gp107_acr_accepts_valid_fixtures() {
        let boot = bootloader(0x80);
        let data = ucode((0, 0x100), (0x100, 0x80), (0x200, 0x400), 0x300);
        let firmware = AcrFirmware::parse(&data, &boot).unwrap();
        assert_eq!(firmware.bootloader.len(), 0x80);
        assert_eq!(firmware.boot_address, 0x1000);
        assert_eq!(firmware.non_secure_code(), 0..0x100);
        assert_eq!(firmware.secure_code(), 0x100..0x180);
        assert_eq!(firmware.dmem(), 0x200..0x600);
        assert_eq!(
            parse_stock(&boot, (0, 0x100), (0x100, 0x80), (0x200, 0x400), 0x300),
            Ok(())
        );
    }

    #[test]
    fn gp107_acr_rejects_overlapping_container_header_and_image() {
        let boot = bootloader(0x80);
        let mut data = ucode((0, 0x100), (0x100, 0x80), (0x200, 0x400), 0x300);
        set_u32(&mut data, 16, 0x10);
        assert_eq!(
            AcrFirmware::parse(&data, &boot).map(|_| ()),
            Err(Error::Firmware)
        );

        let valid = ucode((0, 0x100), (0x100, 0x80), (0x200, 0x400), 0x300);
        let mut boot_overlap = bootloader(0x80);
        set_u32(&mut boot_overlap, 16, 0x30);
        assert_eq!(
            AcrFirmware::parse(&valid, &boot_overlap).map(|_| ()),
            Err(Error::Firmware)
        );
    }

    #[test]
    fn gp107_acr_rejects_empty_bootloader_code_section() {
        let boot = bootloader(0);
        assert_eq!(
            parse_ucode(&boot, (0, 0x100), (0x100, 0x80), (0x200, 0x400), 0x300),
            Err(Error::Firmware)
        );
        assert_eq!(
            parse_stock(&boot, (0, 0x100), (0x100, 0x80), (0x200, 0x400), 0x300),
            Err(Error::Firmware)
        );
    }

    #[test]
    fn gp107_acr_rejects_nonzero_signature_patch_index() {
        let boot = bootloader(0x80);
        for index in [1, 16] {
            let mut data = ucode((0, 0x100), (0x100, 0x80), (0x200, 0x400), 0x300);
            set_u32(&mut data, 0x44, index);
            assert_eq!(
                AcrFirmware::parse(&data, &boot).map(|_| ()),
                Err(Error::Firmware)
            );
        }
    }

    #[test]
    fn gp107_acr_rejects_overlapping_code_and_dmem_sections() {
        let boot = bootloader(0x80);
        for (non_secure, secure, dmem) in [
            ((0, 0x500), (0x100, 0x80), (0x200, 0x400)),
            ((0, 0x100), (0x1f0, 0x10), (0x200, 0x400)),
        ] {
            assert_eq!(
                parse_ucode(&boot, non_secure, secure, dmem, 0x300),
                Err(Error::Firmware)
            );
            assert_eq!(
                parse_stock(&boot, non_secure, secure, dmem, 0x300),
                Err(Error::Firmware)
            );
        }
    }

    #[test]
    fn gp107_acr_boot_descriptor_rejects_wrapping_image_span() {
        let image = [0xa5u8; 0x600];
        let signature = [0x5a; 16];
        let firmware = AcrFirmware {
            bootloader: &[],
            boot_address: 0,
            non_secure_code: 0..0x100,
            secure_code: 0x100..0x180,
            dmem: 0x200..0x600,
            image: &image,
            signature_offset: 0x300,
            production: &signature,
            debug: &signature,
            stock_load: false,
        };
        let mut output = [0u8; 0x4c];
        assert_eq!(
            firmware.boot_descriptor(0xffff_ffff_ffff_fc00, &mut output),
            Err(Error::Placement)
        );
        assert_eq!(firmware.boot_descriptor(0x1000, &mut output), Ok(()));
        assert_eq!(
            u32::from_le_bytes(output[36..40].try_into().unwrap()),
            0x1000
        );
        assert_eq!(
            u32::from_le_bytes(output[64..68].try_into().unwrap()),
            0x1200
        );
    }

    #[test]
    fn gp107_acr_stock_boot_descriptor_writes_0x54_bytes() {
        let image = [0xa5u8; 0x600];
        let signature = [0x5a; 16];
        let firmware = AcrFirmware {
            bootloader: &[],
            boot_address: 0,
            non_secure_code: 0..0x100,
            secure_code: 0x100..0x180,
            dmem: 0x200..0x600,
            image: &image,
            signature_offset: 0x300,
            production: &signature,
            debug: &signature,
            stock_load: true,
        };
        assert_eq!(firmware.boot_descriptor_bytes(), 0x54);
        let mut output = [0xffu8; 0x54];
        assert_eq!(firmware.boot_descriptor(0x1000, &mut output), Ok(()));
        assert_eq!(word(&output, 32), 1);
        assert_eq!(word(&output, 36), 0x1000);
        assert_eq!(word(&output, 40), 0);
        assert_eq!(word(&output, 44), 0);
        assert_eq!(word(&output, 48), 0x100);
        assert_eq!(word(&output, 52), 0x100);
        assert_eq!(word(&output, 56), 0x80);
        assert_eq!(word(&output, 60), 0);
        assert_eq!(word(&output, 64), 0x1200);
        assert_eq!(word(&output, 68), 0);
        assert_eq!(word(&output, 72), 0x400);
        assert_eq!(&output[76..84], &[0; 8]);
        assert!(output[..32].iter().all(|&byte| byte == 0));
        for length in [0x4c, 0x55] {
            let mut wrong = vec![0xffu8; length];
            assert_eq!(
                firmware.boot_descriptor(0x1000, &mut wrong),
                Err(Error::Output)
            );
            assert!(wrong.iter().all(|&byte| byte == 0xff));
        }
    }
}

#[cfg(test)]
mod load_signature_tests {
    use super::*;

    #[test]
    fn load_rejects_a_signature_slot_that_overlaps_descriptor_fields() {
        let image = [0; 0x400];
        let signature = [0x5a; 16];
        let mut output = [0xff; 0x400];
        let mut firmware = AcrFirmware {
            bootloader: &[],
            boot_address: 0,
            non_secure_code: 0..4,
            secure_code: 4..8,
            dmem: 0x100..0x400,
            image: &image,
            signature_offset: 0x310,
            production: &signature,
            debug: &signature,
            stock_load: false,
        };
        for stock_load in [false, true] {
            firmware.stock_load = stock_load;
            firmware.signature_offset = 0x310;
            assert_eq!(
                firmware.prepare_load(0x40000, 0x80000, 0x40000, false, &mut output),
                Err(Error::Firmware)
            );
            firmware.signature_offset = 0x180;
            assert_eq!(
                firmware.prepare_load(0x40000, 0x80000, 0x40000, false, &mut output),
                Ok(())
            );
            assert_eq!(output[0x180..0x190], signature);
        }
    }

    #[test]
    fn prepare_load_writes_region_descriptor_fields() {
        let image = [0xa5u8; 0x400];
        let production = [0x5a; 16];
        let debug = [0x11; 16];
        for (stock_load, read_mask) in [(false, 0xf), (true, 0xc)] {
            let firmware = AcrFirmware {
                bootloader: &[],
                boot_address: 0,
                non_secure_code: 0x280..0x300,
                secure_code: 0x300..0x340,
                dmem: 0..0x280,
                image: &image,
                signature_offset: 0x100,
                production: &production,
                debug: &debug,
                stock_load,
            };
            let mut output = [0xffu8; 0x420];
            firmware
                .prepare_load(0x40000, 0x80000, 0x40000, false, &mut output)
                .unwrap();
            assert_eq!(&output[0x100..0x110], &production);
            for (offset, value) in [
                (0x210, 1),
                (0x21c, 2),
                (0x220, 0x800),
                (0x224, 0xc00),
                (0x228, 1),
                (0x22c, read_mask),
                (0x230, 0xc),
                (0x234, 2),
                (0x238, 0x400),
            ] {
                assert_eq!(
                    u32::from_le_bytes(output[offset..offset + 4].try_into().unwrap()),
                    value,
                    "offset {offset:#x}"
                );
            }
            assert_eq!(output[0x23c..0x240], [0xa5; 4]);
            assert_eq!(output[0x400..], [0xff; 0x20]);
        }
    }
}
