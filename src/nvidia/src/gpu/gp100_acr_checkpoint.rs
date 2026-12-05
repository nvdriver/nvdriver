//! Pure acceptance policy for the isolated GP100 signed-PMU-ACR checkpoint.
//! Hardware transport and logging live in the kernel adapter. This policy does
//! not claim that PIO ACR constructed the complete stock mapped-WPR image.

use super::firmware_pack::Gp100AcrInventory;

pub const GP100_BOOT0: u32 = 0x1300_00a1;
pub const STOCK_POST: u32 = 2;
pub const STOCK_CSTATUS: u32 = 0x209;
pub const STOCK_WPR_LO: u32 = 0x03fc_d002;
pub const STOCK_WPR_HI: u32 = 0x03fc_d603;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Evidence {
    pub boot0: u32,
    pub post_before: u32,
    pub cstatus_before: u32,
    pub mailbox0: u32,
    pub post_after: u32,
    pub cstatus_after: u32,
    pub wpr_lo_after: u32,
    pub wpr_hi_after: u32,
    pub records: u32,
    pub image_decoded_bytes: u32,
    pub metadata_bytes: u32,
    pub signature_mask: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Identity,
    Firmware,
    Execution,
    WprGuard,
}

fn sane(value: u32) -> bool {
    value != u32::MAX && value >> 20 != 0xbad
}

pub fn validate_inventory(i: Gp100AcrInventory) -> Result<(), Error> {
    if i.records != 10
        || i.image_decoded_bytes != 12_288
        || i.metadata_bytes != 36
        || i.signature_mask != 3
    {
        return Err(Error::Firmware);
    }
    Ok(())
}

pub fn validate(e: Evidence) -> Result<(), Error> {
    if !sane(e.boot0)
        || !sane(e.post_before)
        || !sane(e.cstatus_before)
        || !sane(e.post_after)
        || !sane(e.cstatus_after)
        || e.boot0 != GP100_BOOT0
        || e.post_before != STOCK_POST
        || e.post_after != STOCK_POST
        || e.cstatus_before != STOCK_CSTATUS
        || e.cstatus_after != STOCK_CSTATUS
    {
        return Err(Error::Identity);
    }
    validate_inventory(Gp100AcrInventory {
        records: e.records,
        image_decoded_bytes: e.image_decoded_bytes,
        metadata_bytes: e.metadata_bytes,
        signature_mask: e.signature_mask,
    })?;
    if !sane(e.mailbox0) || e.mailbox0 != 0 {
        return Err(Error::Execution);
    }
    if !sane(e.wpr_lo_after)
        || !sane(e.wpr_hi_after)
        || e.wpr_lo_after != STOCK_WPR_LO
        || e.wpr_hi_after != STOCK_WPR_HI
    {
        return Err(Error::WprGuard);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn good() -> Evidence {
        Evidence {
            boot0: GP100_BOOT0,
            post_before: STOCK_POST,
            cstatus_before: STOCK_CSTATUS,
            mailbox0: 0,
            post_after: STOCK_POST,
            cstatus_after: STOCK_CSTATUS,
            wpr_lo_after: STOCK_WPR_LO,
            wpr_hi_after: STOCK_WPR_HI,
            records: 10,
            image_decoded_bytes: 12_288,
            metadata_bytes: 36,
            signature_mask: 3,
        }
    }
    #[test]
    fn exact_archive_evidence_passes() {
        assert_eq!(validate(good()), Ok(()));
    }
    #[test]
    fn sentinel_identity_fails() {
        let mut e = good();
        e.post_after = 0xbadf_3000;
        assert_eq!(validate(e), Err(Error::Identity));
    }
    #[test]
    fn changed_firmware_fails() {
        let mut e = good();
        e.signature_mask = 1;
        assert_eq!(validate(e), Err(Error::Firmware));
    }
    #[test]
    fn incomplete_inventory_is_rejected_before_hardware() {
        let valid = Gp100AcrInventory {
            records: 10,
            image_decoded_bytes: 12_288,
            metadata_bytes: 36,
            signature_mask: 3,
        };
        assert_eq!(validate_inventory(valid), Ok(()));
        assert_eq!(
            validate_inventory(Gp100AcrInventory {
                records: 9,
                ..valid
            }),
            Err(Error::Firmware)
        );
        assert_eq!(
            validate_inventory(Gp100AcrInventory {
                signature_mask: 1,
                ..valid
            }),
            Err(Error::Firmware)
        );
    }

    #[test]
    fn nonzero_mailbox_fails() {
        let mut e = good();
        e.mailbox0 = 1;
        assert_eq!(validate(e), Err(Error::Execution));
    }
    #[test]
    fn absent_wpr_is_separate_guard() {
        let mut e = good();
        e.wpr_lo_after = 2;
        e.wpr_hi_after = 3;
        assert_eq!(validate(e), Err(Error::WprGuard));
    }
    #[test]
    fn sentinel_wpr_fails() {
        let mut e = good();
        e.wpr_lo_after = u32::MAX;
        assert_eq!(validate(e), Err(Error::WprGuard));
    }
}
