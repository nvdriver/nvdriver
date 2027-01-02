// SPDX-License-Identifier: MIT
//
// GP107 protected-memory image layout reference: Linux v6.8 Nouveau
// nvkm/subdev/acr/gp102.c, nvkm/subdev/acr/lsfw.c,
// nvkm/engine/gr/gm200.c, and nvkm/engine/sec2/gp102.c.
// Copyright 2015 Red Hat Inc.
// Copyright 2019 Red Hat Inc.
// Copyright (c) 2017, NVIDIA CORPORATION. All rights reserved.
//
// Permission is hereby granted, free of charge, to any person obtaining a
// copy of this software and associated documentation files (the "Software"),
// to deal in the Software without restriction, including without limitation
// the rights to use, copy, modify, merge, publish, distribute, sublicense,
// and/or sell copies of the Software, and to permit persons to whom the
// Software is furnished to do so, subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included
// in all copies or substantial portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
// IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
// FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL
// THE COPYRIGHT HOLDER(S) OR AUTHOR(S) BE LIABLE FOR ANY CLAIM, DAMAGES OR
// OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE,
// ARISING FROM, OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR
// OTHER DEALINGS IN THE SOFTWARE.

use super::lsf_entry::{BootstrapOwner, Entry, Loader, Placement, Policy};
use super::lsf_image::Signature;
use super::wpr_blob::{FALCON_FECS, FALCON_GPCCS, FALCON_SEC2};

const FIRST_LSB: u32 = 0x300;
const WPR_ALIGNMENT: u32 = 0x4_0000;
const SEC2_EMEM_ARGUMENT: u32 = 0x100_0000;
const SEC2_UCODE_DMA: u32 = 6;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Firmware,
    Placement,
    Output,
}

#[derive(Clone, Copy)]
pub struct GraphicsFirmware<'a> {
    pub bootloader: &'a [u8],
    pub instructions: &'a [u8],
    pub data: &'a [u8],
    pub signature: &'a [u8],
}

#[derive(Clone, Copy)]
pub struct Sec2Firmware<'a> {
    pub descriptor: &'a [u8],
    pub image: &'a [u8],
    pub signature: &'a [u8],
}

struct Client<'a> {
    signature: Signature<'a>,
    loader: Loader,
    parts: [&'a [u8]; 3],
    image_bytes: u32,
}

fn aligned(value: u32, alignment: u32) -> Result<u32, Error> {
    Ok(value.checked_add(alignment - 1).ok_or(Error::Placement)? & !(alignment - 1))
}

fn word(input: &[u8], offset: usize) -> Result<u32, Error> {
    crate::le::get::u32(input, offset).ok_or(Error::Firmware)
}

fn signed_for(signature: &[u8], id: u32) -> Result<Signature<'_>, Error> {
    let parsed = Signature::parse(signature).map_err(|_| Error::Firmware)?;
    if parsed.falcon_id() != id || parsed.supports_versioning() == 0 {
        return Err(Error::Firmware);
    }
    Ok(parsed)
}

#[inline(always)]
fn graphics(input: GraphicsFirmware<'_>, id: u32) -> Result<Client<'_>, Error> {
    let descriptor = word(input.bootloader, 12)? as usize;
    let image_start = word(input.bootloader, 16)? as usize;
    let Some(descriptor) = input
        .bootloader
        .get(descriptor..)
        .and_then(|bytes| bytes.get(..24))
    else {
        return Err(Error::Firmware);
    };
    let bootloader_size = aligned(word(descriptor, 12)?, 256)?;
    let code_offset = word(descriptor, 8)?;
    let available = word(input.bootloader, 20)?;
    if bootloader_size == 0
        || code_offset
            .checked_add(bootloader_size)
            .ok_or(Error::Firmware)?
            > available
        || input.instructions.is_empty()
        || input.data.is_empty()
    {
        return Err(Error::Firmware);
    }
    let code_start = image_start
        .checked_add(code_offset as usize)
        .ok_or(Error::Firmware)?;
    let bootloader_end = code_start
        .checked_add(bootloader_size as usize)
        .ok_or(Error::Firmware)?;
    let bootloader = input
        .bootloader
        .get(code_start..bootloader_end)
        .ok_or(Error::Firmware)?;
    let bootloader_imem_offset = word(descriptor, 0)?
        .checked_mul(256)
        .ok_or(Error::Firmware)?;
    let code_size = aligned(
        u32::try_from(input.instructions.len()).map_err(|_| Error::Firmware)?,
        256,
    )?;
    let data_size = aligned(
        u32::try_from(input.data.len()).map_err(|_| Error::Firmware)?,
        256,
    )?;
    let app_size = code_size.checked_add(data_size).ok_or(Error::Firmware)?;
    Ok(Client {
        signature: signed_for(input.signature, id)?,
        loader: Loader {
            bootloader_size,
            bootloader_imem_offset,
            app_start: bootloader_size,
            app_size,
            app_entry: 0,
            code_offset: 0,
            code_size,
            data_offset: code_size,
            data_size,
        },
        parts: [bootloader, input.instructions, input.data],
        image_bytes: bootloader_size
            .checked_add(app_size)
            .ok_or(Error::Firmware)?,
    })
}

#[inline(always)]
fn sec2(input: Sec2Firmware<'_>) -> Result<Client<'_>, Error> {
    let desc = input.descriptor;
    if desc.len() != word(desc, 0)? as usize || word(desc, 80)? != 0 {
        return Err(Error::Firmware);
    }
    let loader = Loader {
        bootloader_size: aligned(word(desc, 84)?, 256)?,
        bootloader_imem_offset: word(desc, 88)?,
        app_start: word(desc, 96)?,
        app_size: aligned(word(desc, 100)?, 256)?,
        app_entry: word(desc, 108)?,
        code_offset: word(desc, 116)?,
        code_size: word(desc, 120)?,
        data_offset: word(desc, 124)?,
        data_size: word(desc, 128)?,
    };
    let image_bytes = loader
        .app_start
        .checked_add(loader.app_size)
        .ok_or(Error::Firmware)?;
    let code_end = loader
        .code_offset
        .checked_add(loader.code_size)
        .ok_or(Error::Firmware)?;
    let data_end = loader
        .data_offset
        .checked_add(loader.data_size)
        .ok_or(Error::Firmware)?;
    if image_bytes as usize != input.image.len()
        || loader.bootloader_size == 0
        || loader.app_start < loader.bootloader_size
        || (loader.app_start | loader.code_offset | loader.data_offset) & 255 != 0
        || code_end > loader.data_offset
        || data_end > loader.app_size
    {
        return Err(Error::Firmware);
    }
    Ok(Client {
        signature: signed_for(input.signature, FALCON_SEC2)?,
        loader,
        parts: [input.image, &[], &[]],
        image_bytes,
    })
}

fn next_entry(cursor: u32, bytes: u32) -> Result<u32, Error> {
    Placement::calculate(cursor, bytes, None)
        .map(|placement| placement.next_offset)
        .map_err(|_| Error::Placement)
}

#[inline(never)]
fn write_entry(
    client: &Client<'_>,
    cursor: u32,
    index: usize,
    wpr_address: u64,
    output: &mut [u8],
) -> Result<u32, Error> {
    let controller = client.signature.falcon_id() == FALCON_SEC2;
    let mut entry = Entry::from_loader(
        client.signature,
        client.loader,
        client.image_bytes,
        Policy {
            bootstrap_owner: BootstrapOwner::Seven,
            falcon_3a2: !controller,
            owner_513: false,
        },
    );
    let placement = entry.place(cursor).map_err(|_| Error::Placement)?;
    let (table, records) = output.split_at_mut(placement.lsb_offset as usize);
    entry
        .write_headers(&mut table[index * 24..], records, true)
        .map_err(|_| Error::Placement)?;
    let img = placement.image_offset as usize;
    let code = img + (client.loader.app_start + client.loader.code_offset) as usize;
    let data = img + (client.loader.app_start + client.loader.data_offset) as usize;
    for (offset, payload) in [img, code, data].into_iter().zip(client.parts.iter()) {
        crate::le::idx::copy(&mut output[offset..offset + payload.len()], payload);
    }
    entry
        .write_boot_descriptor(
            wpr_address,
            if controller { SEC2_UCODE_DMA } else { 0 },
            controller.then_some(SEC2_EMEM_ARGUMENT),
            &mut output[placement.bootloader_data_offset as usize..],
        )
        .map_err(|_| Error::Placement)?;
    Ok(placement.next_offset)
}

// Keep the descriptor parser and each serialization in a separate frame:
// the kernel target cannot use aggregate stack copies via memcpy.
#[inline(never)]
fn inspect_graphics(input: GraphicsFirmware<'_>, id: u32) -> Result<u32, Error> {
    Ok(graphics(input, id)?.image_bytes)
}
#[inline(never)]
fn inspect_sec2(input: Sec2Firmware<'_>) -> Result<u32, Error> {
    Ok(sec2(input)?.image_bytes)
}
#[inline(never)]
fn write_graphics(
    input: GraphicsFirmware<'_>,
    id: u32,
    cursor: u32,
    index: usize,
    wpr_address: u64,
    output: &mut [u8],
) -> Result<u32, Error> {
    write_entry(&graphics(input, id)?, cursor, index, wpr_address, output)
}
#[inline(never)]
fn write_sec2(
    input: Sec2Firmware<'_>,
    cursor: u32,
    wpr_address: u64,
    output: &mut [u8],
) -> Result<u32, Error> {
    write_entry(&sec2(input)?, cursor, 2, wpr_address, output)
}

/// Builds the signed GP107 shadow image for a caller-provided final WPR
/// address. The returned size is one region; the paired shadow and protected
/// regions each occupy that many bytes. Signature verification belongs to ACR.
pub fn compose(
    fecs: GraphicsFirmware<'_>,
    gpccs: GraphicsFirmware<'_>,
    controller: Sec2Firmware<'_>,
    wpr_address: u64,
    output: &mut [u8],
) -> Result<u32, Error> {
    if wpr_address & u64::from(WPR_ALIGNMENT - 1) != 0 {
        return Err(Error::Placement);
    }
    let next = next_entry(FIRST_LSB, inspect_graphics(fecs, FALCON_FECS)?)?;
    let next = next_entry(next, inspect_graphics(gpccs, FALCON_GPCCS)?)?;
    let next = next_entry(next, inspect_sec2(controller)?)?;
    let region = aligned(next, WPR_ALIGNMENT)?;
    wpr_address
        .checked_add(u64::from(region))
        .ok_or(Error::Placement)?;
    let output = output.get_mut(..region as usize).ok_or(Error::Output)?;
    crate::le::idx::zero(output);
    let next = write_graphics(fecs, FALCON_FECS, FIRST_LSB, 0, wpr_address, output)?;
    let next = write_graphics(gpccs, FALCON_GPCCS, next, 1, wpr_address, output)?;
    write_sec2(controller, next, wpr_address, output)?;
    crate::le::idx::put_u32(output, 3 * 24, u32::MAX);
    Ok(region)
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use std::vec;
    use std::vec::Vec;

    // ── helpers ──────────────────────────────────────────────────────────────

    /// Build a minimal fake bootloader (>=24-byte header + 24-byte descriptor).
    /// Header words: [0..12]=unused, [12..16]=desc_offset, [16..20]=image_start,
    /// [20..24]=available_bytes.  Descriptor words: [0..4]=imem_pages (×256),
    /// [8..12]=code_offset, [12..16]=bootloader_size_raw.
    ///
    /// The buffer carries the whole payload `graphics` slices out of the bootloader,
    /// not just the descriptor: `code_start = image_start + code_offset` and the span
    /// runs `aligned(bootloader_size_raw, 256)` bytes, so offsets 72..328 must exist.
    /// A header+descriptor-only buffer (48 bytes) would make `graphics` fail the
    /// `bootloader.get(code_start..bootloader_end)` lookup instead of reaching the
    /// guard a test wants to pin down.
    fn fake_bootloader(desc_off: usize, image_start: usize, available: u32) -> Vec<u8> {
        let code_offset = 24usize;
        let bootloader_size = 256usize;
        let len = (desc_off + 24).max(image_start + code_offset + bootloader_size);
        let mut v = vec![0u8; len];
        v[12..16].copy_from_slice(&(desc_off as u32).to_le_bytes());
        v[16..20].copy_from_slice(&(image_start as u32).to_le_bytes());
        v[20..24].copy_from_slice(&available.to_le_bytes());
        // descriptor: imem_pages=1, code_offset=24, bootloader_size_raw=256
        v[desc_off..desc_off + 4].copy_from_slice(&1u32.to_le_bytes());
        v[desc_off + 8..desc_off + 12].copy_from_slice(&24u32.to_le_bytes());
        v[desc_off + 12..desc_off + 16].copy_from_slice(&256u32.to_le_bytes());
        // Fill the bootloader payload with a nonzero pattern so the compose test can
        // detect a missing or misplaced parts[0] copy (CodeRabbit 5077458750).
        let payload = image_start + code_offset;
        for (i, b) in v[payload..payload + bootloader_size].iter_mut().enumerate() {
            *b = (i as u8).wrapping_add(0x80);
        }
        v
    }

    /// Build a 192-byte Signature that passes Signature::parse (dep_count at word 84 ≤ 11)
    /// and reports the given falcon_id (word 72) and supports_versioning (word 76 ≠ 0).
    fn fake_signature(falcon_id: u32) -> Vec<u8> {
        let mut s = vec![0u8; 192];
        s[72..76].copy_from_slice(&falcon_id.to_le_bytes()); // falcon_id()
        s[76..80].copy_from_slice(&1u32.to_le_bytes()); // supports_versioning() != 0
        s[84..88].copy_from_slice(&0u32.to_le_bytes()); // dep_count = 0 (≤ 11)
        s
    }

    // ── compose: WPR alignment check ─────────────────────────────────────────

    #[test]
    fn compose_rejects_misaligned_wpr_address() {
        // WPR_ALIGNMENT = 0x4_0000; any address not a multiple of 256 KiB is rejected
        // BEFORE any firmware parsing, so the inputs can be empty slices.
        let empty: &[u8] = &[];
        let fw = GraphicsFirmware {
            bootloader: empty,
            instructions: empty,
            data: empty,
            signature: empty,
        };
        let sec2 = Sec2Firmware {
            descriptor: empty,
            image: empty,
            signature: empty,
        };
        // wpr_address 0x4_0004 is misaligned by 4 bytes
        assert_eq!(
            compose(fw, fw, sec2, u64::from(WPR_ALIGNMENT) + 4, &mut []),
            Err(Error::Placement)
        );
    }

    // ── word(): safe u32 extraction ──────────────────────────────────────────

    #[test]
    fn word_rejects_out_of_bounds_offset() {
        let short = [0u8; 2];
        assert_eq!(word(&short, 0), Err(Error::Firmware)); // only 2 bytes, need 4
        assert_eq!(word(&[], 0), Err(Error::Firmware));
    }

    #[test]
    fn word_reads_little_endian_u32() {
        let buf = [0x78u8, 0x56, 0x34, 0x12];
        assert_eq!(word(&buf, 0), Ok(0x12345678));
    }

    // ── graphics(): empty instructions rejected ─────────────────────────────

    #[test]
    fn graphics_rejects_empty_instructions() {
        let bl = fake_bootloader(24, 48, 1024);
        let sig = fake_signature(FALCON_FECS);
        // Control case first: with the same fixture and nonempty instructions the call
        // must succeed, so the empty-instructions guard is the only thing that can make
        // the assertion below fail.
        let accepted = GraphicsFirmware {
            bootloader: &bl,
            instructions: &[0u8; 256],
            data: &[0u8; 256],
            signature: &sig,
        };
        assert!(
            graphics(accepted, FALCON_FECS).is_ok(),
            "fixture must parse and load with nonempty instructions"
        );
        let rejected = GraphicsFirmware {
            bootloader: &bl,
            instructions: &[],
            data: &[0u8; 256],
            signature: &sig,
        };
        assert_eq!(graphics(rejected, FALCON_FECS).err(), Some(Error::Firmware));
    }

    // ── Placement::calculate (exposed through next_entry) ────────────────────

    #[test]
    fn next_entry_advances_cursor_past_image_and_boot_data() {
        // image_bytes = 0 → cursor=FIRST_LSB=0x300 → lsb@0x300, image@align(0x3f0,4096)=0x1000
        // bootdata = align(0x1000, 256) = 0x1000; next = 0x1000 + 256 = 0x1100
        let r = next_entry(0x300, 0);
        assert!(r.is_ok(), "next_entry(0x300, 0) = {r:?}");
        assert_eq!(r.unwrap(), 0x1100);
    }

    // ── compose: full valid image, truncated output, malformed SEC2 ─────────

    /// Build a 256-byte SEC2 descriptor whose Loader places a 512-byte app
    /// (bootloader 256..512, code 512..768, data 768..1024) inside a 1024-byte
    /// image, matching `fake_sec2_fixture`.
    fn fake_sec2_descriptor() -> Vec<u8> {
        let mut d = vec![0u8; 256];
        for (offset, value) in [
            (0usize, 256u32), // descriptor length == len(desc)
            (84, 256),        // bootloader_size raw (aligned(256, 256) = 256)
            (96, 512),        // app_start, 256-aligned, >= bootloader_size
            (100, 512),       // app_size raw (aligned = 512)
            (108, 0x90),      // app_entry
            (116, 0),         // code_offset inside the app
            (120, 256),       // code_size
            (124, 256),       // data_offset inside the app
            (128, 256),       // data_size; code_end 256 <= data_offset, data_end 512 <= app_size
        ] {
            d[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
        }
        d
    }

    fn fake_sec2_image() -> Vec<u8> {
        (0..1024u32).map(|w| 0x50u8.wrapping_add(w as u8)).collect()
    }

    fn fake_sig(id: u32, version: u32) -> Vec<u8> {
        let mut s = vec![0u8; 192];
        s[72..76].copy_from_slice(&id.to_le_bytes());
        s[76..80].copy_from_slice(&1u32.to_le_bytes()); // supports_versioning != 0
        s[80..84].copy_from_slice(&version.to_le_bytes());
        s
    }

    /// One complete, valid GP107 image pair for `compose`: the fecs fixture, a
    /// gpccs fixture with the same geometry, and the SEC2 client. The buffers
    /// are leaked so the fixtures are `'static` and copy freely between tests.
    fn fake_full_fixture() -> (
        GraphicsFirmware<'static>,
        GraphicsFirmware<'static>,
        Sec2Firmware<'static>,
    ) {
        let bl: &'static [u8] =
            std::boxed::Box::leak(fake_bootloader(24, 48, 1024).into_boxed_slice());
        let ins: &'static [u8] = std::boxed::Box::leak(
            (0..256u32)
                .map(|w| 0x11u8.wrapping_mul(w as u8))
                .collect::<Vec<u8>>()
                .into_boxed_slice(),
        );
        let dat: &'static [u8] = std::boxed::Box::leak(
            (0..256u32)
                .map(|w| 0x22u8.wrapping_mul(w as u8))
                .collect::<Vec<u8>>()
                .into_boxed_slice(),
        );
        let s2d: &'static [u8] = std::boxed::Box::leak(fake_sec2_descriptor().into_boxed_slice());
        let s2i: &'static [u8] = std::boxed::Box::leak(fake_sec2_image().into_boxed_slice());
        let s2sig: &'static [u8] =
            std::boxed::Box::leak(fake_sig(FALCON_SEC2, 0).into_boxed_slice());
        let fecs = GraphicsFirmware {
            bootloader: bl,
            instructions: ins,
            data: dat,
            signature: std::boxed::Box::leak(fake_sig(FALCON_FECS, 0x1234).into_boxed_slice()),
        };
        let gpccs = GraphicsFirmware {
            bootloader: bl,
            instructions: ins,
            data: dat,
            signature: std::boxed::Box::leak(fake_sig(FALCON_GPCCS, 0x4321).into_boxed_slice()),
        };
        let sec2 = Sec2Firmware {
            descriptor: s2d,
            image: s2i,
            signature: s2sig,
        };
        (fecs, gpccs, sec2)
    }

    #[test]
    fn compose_serializes_a_full_valid_image() {
        let (fecs, gpccs, sec2) = fake_full_fixture();
        let mut out = vec![0xa5u8; 0x4_0000];
        // Geometry, from Placement::calculate over the three clients:
        // fecs  lsb@0x300 image@0x1000 bootdata@0x1300 -> next 0x1400
        // gpccs lsb@0x1400 image@0x2000 bootdata@0x2300 -> next 0x2400
        // sec2  lsb@0x2400 image@0x3000 bootdata@0x3400 -> next 0x3500
        // region = align(0x3500, WPR_ALIGNMENT) = 0x4_0000
        let wpr_address = 0x8000_0000u64;
        assert_eq!(
            compose(fecs, gpccs, sec2, wpr_address, &mut out),
            Ok(0x4_0000)
        );
        let word = |off: usize| crate::le::get::u32(&out, off).unwrap();
        // Header table: three entries then the u32::MAX terminator.
        for (index, (id, lsb)) in [(2u32, 0x300u32), (3, 0x1400), (7, 0x2400)]
            .into_iter()
            .enumerate()
        {
            let base = index * 24;
            assert_eq!(word(base), id, "entry {index} falcon id");
            assert_eq!(word(base + 4), lsb, "entry {index} lsb offset");
            assert_eq!(word(base + 8), 7, "entry {index} bootstrap owner");
            // falcon_3a2 is !controller: set for FECS/GPCCS, clear for SEC2.
            assert_eq!(word(base + 12), u32::from(id != 7), "entry {index} 3a2");
            assert_eq!(word(base + 20), 1, "entry {index} valid flag");
        }
        // populate=true takes the version from a versioning-capable signature.
        assert_eq!(word(16), 0x1234, "fecs version");
        assert_eq!(word(24 + 16), 0x4321, "gpccs version");
        assert_eq!(word(2 * 24 + 16), 0, "sec2 version");
        assert_eq!(word(3 * 24), u32::MAX, "table terminator");
        assert_eq!(word(3 * 24 + 4), 0, "nothing after the terminator");
        // LSB headers carry the placement: image offset at +192, and for a
        // loader client the aligned bootloader size (256) at +204.
        assert_eq!(word(0x300 + 192), 0x1000, "fecs lsb image offset");
        assert_eq!(word(0x300 + 204), 256, "fecs lsb bootloader size");
        // The three payloads are serialized at their image/code/data offsets.
        let bl_payload: Vec<u8> = (0..256u32).map(|i| (i as u8).wrapping_add(0x80)).collect();
        assert_eq!(
            &out[0x1000..0x1100],
            &bl_payload[..],
            "fecs bootloader span"
        );
        let ins: Vec<u8> = (0..256u32).map(|w| 0x11u8.wrapping_mul(w as u8)).collect();
        let dat: Vec<u8> = (0..256u32).map(|w| 0x22u8.wrapping_mul(w as u8)).collect();
        assert_eq!(&out[0x1100..0x1200], &ins[..], "fecs code at img+256");
        assert_eq!(&out[0x1200..0x1300], &dat[..], "fecs data at img+512");
        // SEC2 serializes its whole 1024-byte image at img; its boot
        // descriptor starts immediately at the reserved 0x3400.
        let s2i: Vec<u8> = (0..1024u32).map(|w| 0x50u8.wrapping_add(w as u8)).collect();
        assert_eq!(&out[0x3000..0x3400], &s2i[..], "sec2 image");
        // Boot descriptors at the reserved 256-byte spans; the zeroed bytes
        // after the fecs descriptor (compose zero-fills the whole region)
        // show exactly 84 bytes were written there.
        // code = wpr_address + image_offset + app_start, data = code + data_offset.
        assert_eq!(word(0x1300 + 0x20), 0, "fecs dma context");
        assert_eq!(word(0x1300 + 0x24), 0x8000_1100, "fecs code base low");
        assert_eq!(word(0x1300 + 0x28), 0, "fecs code base high");
        assert_eq!(word(0x1300 + 0x30), 256, "fecs code size");
        assert_eq!(word(0x1300 + 0x40), 0x8000_1200, "fecs data base low");
        assert_eq!(word(0x1300 + 0x48), 256, "fecs data size");
        assert_eq!(word(0x1300 + 0x4c), 0, "fecs has no argument block");
        assert_eq!(
            &out[0x1300 + 84..0x1300 + 100],
            &[0u8; 16],
            "fecs boot tail zero-filled"
        );
        // SEC2 carries the ucode DMA context and the DMEM argument offset.
        assert_eq!(word(0x3400 + 0x20), 6, "sec2 dma context");
        assert_eq!(word(0x3400 + 0x24), 0x8000_3200, "sec2 code base low");
        assert_eq!(word(0x3400 + 0x3c), 0x90, "sec2 app entry");
        assert_eq!(word(0x3400 + 0x40), 0x8000_3300, "sec2 data base low");
        assert_eq!(word(0x3400 + 0x4c), 1, "sec2 argument present");
        assert_eq!(word(0x3400 + 0x50), 0x100_0000, "sec2 argument offset");
        // Everything past the last entry stays in the compose zero-fill.
        assert_eq!(&out[0x3500..0x3510], &[0u8; 16], "past the last entry");
        assert!(
            out[0x3500..].iter().all(|&b| b == 0),
            "region slack zero-filled"
        );
    }

    #[test]
    fn compose_rejects_truncated_output() {
        let (fecs, gpccs, sec2) = fake_full_fixture();
        let mut short = vec![0u8; 0x4_0000 - 1];
        assert_eq!(
            compose(fecs, gpccs, sec2, 0x8000_0000, &mut short),
            Err(Error::Output)
        );
    }

    #[test]
    fn compose_rejects_malformed_sec2() {
        let (fecs, gpccs, sec2) = fake_full_fixture();
        // Control: the uncorrupted fixture composes successfully.
        let mut ok = vec![0u8; 0x4_0000];
        assert_eq!(
            compose(fecs, gpccs, sec2, 0x8000_0000, &mut ok),
            Ok(0x4_0000)
        );
        let mut desc = fake_sec2_descriptor();
        // word(+80) must be zero in a valid SEC2 descriptor.
        desc[80..84].copy_from_slice(&1u32.to_le_bytes());
        let bad = Sec2Firmware {
            descriptor: &desc,
            image: sec2.image,
            signature: sec2.signature,
        };
        assert_eq!(
            compose(fecs, gpccs, bad, 0x8000_0000, &mut vec![0u8; 0x4_0000]),
            Err(Error::Firmware)
        );
        // A descriptor whose word(+0) disagrees with its length is malformed too.
        let mut desc = fake_sec2_descriptor();
        desc[0..4].copy_from_slice(&252u32.to_le_bytes());
        let bad = Sec2Firmware {
            descriptor: &desc,
            image: sec2.image,
            signature: sec2.signature,
        };
        assert_eq!(
            compose(fecs, gpccs, bad, 0x8000_0000, &mut vec![0u8; 0x4_0000]),
            Err(Error::Firmware)
        );
    }
}
