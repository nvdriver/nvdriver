//! Typed, pure serializer for the public 84-byte `RM_FLCN_BL_DMEM_DESC`.
//!
//! This module does not read firmware, allocate memory or touch registers.  A
//! caller must supply addresses from its own mapping and separately establish
//! the authenticity of every byte covered by the descriptor.

pub const BYTES: usize = 0x54;
const DMA_ALIGNMENT: u64 = 0x100;
const SEGMENT_ALIGNMENT: u32 = 0x100;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Alignment,
    CodeBounds,
    CodeOverlap,
    EntryBounds,
    DataBounds,
    AddressOverflow,
}

/// Offsets and lengths supplied by the signed image metadata.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ImageLayout {
    pub non_secure_code_offset: u32,
    pub non_secure_code_size: u32,
    pub secure_code_offset: u32,
    pub secure_code_size: u32,
    pub code_entry_point: u32,
    pub data_size: u32,
}

/// Public `RM_FLCN_BL_DMEM_DESC` fields in wire order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Descriptor {
    pub reserved: [u32; 4],
    pub signature: [u32; 4],
    pub context_dma: u32,
    pub code_dma_base: u64,
    pub layout: ImageLayout,
    pub data_dma_base: u64,
    pub argc: u32,
    pub argv: u32,
}

impl Descriptor {
    /// Construct only after all segment and address bounds have been checked.
    #[allow(clippy::too_many_arguments)]
    pub fn checked(
        reserved: [u32; 4],
        signature: [u32; 4],
        context_dma: u32,
        code_dma_base: u64,
        data_dma_base: u64,
        layout: ImageLayout,
        code_backing_bytes: u32,
        data_backing_bytes: u32,
        argc: u32,
        argv: u32,
    ) -> Result<Self, Error> {
        let aligned = code_dma_base & (DMA_ALIGNMENT - 1) == 0
            && data_dma_base & (DMA_ALIGNMENT - 1) == 0
            && layout.non_secure_code_offset & (SEGMENT_ALIGNMENT - 1) == 0
            && layout.non_secure_code_size & (SEGMENT_ALIGNMENT - 1) == 0
            && layout.secure_code_offset & (SEGMENT_ALIGNMENT - 1) == 0
            && layout.secure_code_size & (SEGMENT_ALIGNMENT - 1) == 0
            && layout.data_size & (SEGMENT_ALIGNMENT - 1) == 0;
        if !aligned {
            return Err(Error::Alignment);
        }
        let non_secure_end = layout
            .non_secure_code_offset
            .checked_add(layout.non_secure_code_size)
            .ok_or(Error::CodeBounds)?;
        let secure_end = layout
            .secure_code_offset
            .checked_add(layout.secure_code_size)
            .ok_or(Error::CodeBounds)?;
        if non_secure_end > code_backing_bytes || secure_end > code_backing_bytes {
            return Err(Error::CodeBounds);
        }
        let separated = non_secure_end <= layout.secure_code_offset
            || secure_end <= layout.non_secure_code_offset;
        if !separated {
            return Err(Error::CodeOverlap);
        }
        let entry_in = |offset: u32, end: u32| {
            offset <= layout.code_entry_point && layout.code_entry_point < end
        };
        if !entry_in(layout.non_secure_code_offset, non_secure_end)
            && !entry_in(layout.secure_code_offset, secure_end)
        {
            return Err(Error::EntryBounds);
        }
        if layout.data_size > data_backing_bytes {
            return Err(Error::DataBounds);
        }
        code_dma_base
            .checked_add(u64::from(non_secure_end.max(secure_end)))
            .ok_or(Error::AddressOverflow)?;
        data_dma_base
            .checked_add(u64::from(layout.data_size))
            .ok_or(Error::AddressOverflow)?;
        Ok(Self {
            reserved,
            signature,
            context_dma,
            code_dma_base,
            layout,
            data_dma_base,
            argc,
            argv,
        })
    }

    pub fn serialize(self) -> [u8; BYTES] {
        let mut bytes = [0u8; BYTES];
        let mut put = |offset: usize, value: u32| {
            bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
        };
        for (index, value) in self.reserved.into_iter().enumerate() {
            put(index * 4, value);
        }
        for (index, value) in self.signature.into_iter().enumerate() {
            put(0x10 + index * 4, value);
        }
        put(0x20, self.context_dma);
        put(0x24, self.code_dma_base as u32);
        put(0x28, (self.code_dma_base >> 32) as u32);
        put(0x2c, self.layout.non_secure_code_offset);
        put(0x30, self.layout.non_secure_code_size);
        put(0x34, self.layout.secure_code_offset);
        put(0x38, self.layout.secure_code_size);
        put(0x3c, self.layout.code_entry_point);
        put(0x40, self.data_dma_base as u32);
        put(0x44, (self.data_dma_base >> 32) as u32);
        put(0x48, self.layout.data_size);
        put(0x4c, self.argc);
        put(0x50, self.argv);
        bytes
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(bytes: [u8; BYTES]) -> [u32; 21] {
        core::array::from_fn(|index| {
            u32::from_le_bytes(bytes[index * 4..index * 4 + 4].try_into().unwrap())
        })
    }

    #[test]
    fn p100_stock_devinit_descriptor_stable_fields_match() {
        let code = 0x1234_5600u64;
        let data = 0x2345_6700u64;
        let desc = Descriptor::checked(
            [0x1e89_8008, 0xffff_8881, 3, 0x20],
            [0; 4],
            4,
            code,
            data,
            ImageLayout {
                non_secure_code_offset: 0,
                non_secure_code_size: 0x100,
                secure_code_offset: 0x100,
                secure_code_size: 0x3900,
                code_entry_point: 0,
                data_size: 0x4100,
            },
            0x3a00,
            0x4100,
            0,
            1,
        )
        .unwrap();
        let mut recorded = [
            0x1e89_8008,
            0xffff_8881,
            3,
            0x20,
            0,
            0,
            0,
            0,
            4,
            0x1e4c_c000,
            1,
            0,
            0x100,
            0x100,
            0x3900,
            0,
            0x1e50_0000,
            1,
            0x4100,
            0,
            1,
        ];
        recorded[9] = code as u32;
        recorded[10] = (code >> 32) as u32;
        recorded[16] = data as u32;
        recorded[17] = (data >> 32) as u32;
        assert_eq!(words(desc.serialize()), recorded);
    }

    #[test]
    fn p100_stock_acr_descriptor_stable_fields_match() {
        let code = 0x3456_7800u64;
        let data = code.checked_add(0x1800).unwrap();
        let desc = Descriptor::checked(
            [0, 0, 0x1e89_8008, 0xffff_8881],
            [0; 4],
            1,
            code,
            data,
            ImageLayout {
                non_secure_code_offset: 0,
                non_secure_code_size: 0x100,
                secure_code_offset: 0x100,
                secure_code_size: 0x1700,
                code_entry_point: 0,
                data_size: 0x1000,
            },
            0x1800,
            0x1000,
            0,
            0,
        )
        .unwrap();
        let mut recorded = [
            0,
            0,
            0x1e89_8008,
            0xffff_8881,
            0,
            0,
            0,
            0,
            1,
            0x0400_0000,
            0,
            0,
            0x100,
            0x100,
            0x1700,
            0,
            0x0400_1800,
            0,
            0x1000,
            0,
            0,
        ];
        recorded[9] = code as u32;
        recorded[10] = (code >> 32) as u32;
        recorded[16] = data as u32;
        recorded[17] = (data >> 32) as u32;
        assert_eq!(words(desc.serialize()), recorded);
    }

    #[test]
    fn descriptor_rejects_bad_inputs_before_serialization() {
        let layout = ImageLayout {
            non_secure_code_offset: 0,
            non_secure_code_size: 0x100,
            secure_code_offset: 0x100,
            secure_code_size: 0x1700,
            code_entry_point: 0,
            data_size: 0x1000,
        };
        let make = |code, data, code_bytes, data_bytes| {
            Descriptor::checked(
                [0; 4], [0; 4], 1, code, data, layout, code_bytes, data_bytes, 0, 0,
            )
        };
        assert!(make(0x1000, 0x2800, 0x1800, 0x1000).is_ok());
        assert_eq!(make(0x1000, 0x2800, 0x17ff, 0x1000), Err(Error::CodeBounds));
        assert_eq!(make(0x1000, 0x2800, 0x1800, 0x0fff), Err(Error::DataBounds));
        assert_eq!(make(0x1001, 0x2800, 0x1800, 0x1000), Err(Error::Alignment));
        assert_eq!(
            make(u64::MAX - 0xfe, 0x2800, 0x1800, 0x1000),
            Err(Error::Alignment)
        );
        assert_eq!(
            make(u64::MAX - 0xfff, 0x2800, 0x1800, 0x1000),
            Err(Error::AddressOverflow)
        );
    }

    #[test]
    fn descriptor_rejects_overlap_and_entry_outside_code() {
        let base = ImageLayout {
            non_secure_code_offset: 0,
            non_secure_code_size: 0x100,
            secure_code_offset: 0x100,
            secure_code_size: 0x1700,
            code_entry_point: 0,
            data_size: 0x1000,
        };
        let make = |layout| {
            Descriptor::checked(
                [0; 4], [0; 4], 1, 0x1000, 0x2800, layout, 0x1800, 0x1000, 0, 0,
            )
        };
        assert_eq!(
            make(ImageLayout {
                secure_code_offset: 0,
                ..base
            }),
            Err(Error::CodeOverlap)
        );
        assert_eq!(
            make(ImageLayout {
                code_entry_point: 0x1800,
                ..base
            }),
            Err(Error::EntryBounds)
        );
    }
}
