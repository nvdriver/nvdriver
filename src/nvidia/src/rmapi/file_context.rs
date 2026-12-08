//! Per-file Rust state behind the C shim's one `void*`.
//!
//! The RM API node used to key a global mapping ledger by the C context's
//! address cast to `u64`. That let a caller ask for another file's mapping by
//! guessing the token, and made "already released" indistinguishable from
//! "never inserted" unless the ledger remembered both. A [`FileContext`] owns
//! its mapping, so the C shim can only reach the mapping of the file it holds.

use super::alloc_registry::FileMappingRecord;

/// Why a mapping context could not be attached.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileMapError {
    /// The file already has a mapping context.
    InUse,
    /// The arguments cannot describe a mapping.
    Invalid,
}

/// The one mapping context a file may have, plus the identity C uses for it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileContext {
    owner: u64,
    mapping: Option<FileMappingRecord>,
}

impl FileContext {
    pub const fn new(owner: u64) -> Self {
        Self {
            owner,
            mapping: None,
        }
    }

    pub const fn owner(&self) -> u64 {
        self.owner
    }

    /// The mapping context, if one is attached. Copy: the record is plain old data.
    pub const fn mapping(&self) -> Option<FileMappingRecord> {
        self.mapping
    }

    /// Attaches a system-memory allocation mapping.
    pub fn insert_alloc(
        &mut self,
        alloc_ptr: usize,
        page_index: u64,
        protection: u32,
        caching: u32,
    ) -> Result<(), FileMapError> {
        if alloc_ptr == 0 {
            return Err(FileMapError::Invalid);
        }
        self.insert(FileMappingRecord {
            owner: self.owner,
            alloc_ptr,
            page_index,
            io_phys: 0,
            io_bytes: 0,
            protection,
            caching,
            is_io: false,
            key: 0,
        })
    }

    /// Attaches a BAR0/BAR1 IO mapping with its generation-checked lease key.
    pub fn insert_io(
        &mut self,
        io_phys: u64,
        io_bytes: u64,
        key: u64,
        protection: u32,
        caching: u32,
    ) -> Result<(), FileMapError> {
        if io_bytes == 0 || io_phys.checked_add(io_bytes).is_none() {
            return Err(FileMapError::Invalid);
        }
        self.insert(FileMappingRecord {
            owner: self.owner,
            alloc_ptr: 0,
            page_index: 0,
            io_phys,
            io_bytes,
            protection,
            caching,
            is_io: true,
            key,
        })
    }

    /// Attaches a scatter-gather BAR1 IO mapping. `scatter_ptr` stays owned by C.
    pub fn insert_io_scatter(
        &mut self,
        scatter_ptr: usize,
        io_bytes: u64,
        protection: u32,
        caching: u32,
    ) -> Result<(), FileMapError> {
        if scatter_ptr == 0 || io_bytes == 0 {
            return Err(FileMapError::Invalid);
        }
        self.insert(FileMappingRecord {
            owner: self.owner,
            alloc_ptr: scatter_ptr,
            page_index: 0,
            io_phys: 0,
            io_bytes,
            protection,
            caching,
            is_io: true,
            key: 0,
        })
    }

    fn insert(&mut self, record: FileMappingRecord) -> Result<(), FileMapError> {
        if self.mapping.is_some() {
            return Err(FileMapError::InUse);
        }
        self.mapping = Some(record);
        Ok(())
    }

    /// Takes the mapping context out. Later calls return `None`.
    pub fn take(&mut self) -> Option<FileMappingRecord> {
        self.mapping.take()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_mapping_per_file_and_owner_is_recorded() {
        let mut context = FileContext::new(0x1000);
        assert_eq!(context.owner(), 0x1000);
        assert!(context.mapping().is_none());
        assert_eq!(context.insert_alloc(0xaa00, 3, 1, 0), Ok(()));
        let record = context.mapping().unwrap();
        assert_eq!(record.owner, 0x1000);
        assert_eq!(record.alloc_ptr, 0xaa00);
        assert_eq!(record.page_index, 3);
        assert!(!record.is_io);

        assert_eq!(
            context.insert_io(0xf000, 0x1000, 7, 3, 2),
            Err(FileMapError::InUse)
        );
        // The rejected insert did not disturb the live mapping.
        assert_eq!(context.mapping().unwrap().alloc_ptr, 0xaa00);
    }

    #[test]
    fn take_is_one_shot() {
        let mut context = FileContext::new(0x20);
        context.insert_io(0xe000_0000, 0x2000, 9, 2, 6).unwrap();
        let record = context.take().unwrap();
        assert_eq!(record.io_phys, 0xe000_0000);
        assert_eq!(record.io_bytes, 0x2000);
        assert_eq!(record.key, 9);
        assert!(record.is_io);
        assert!(context.take().is_none());
    }

    #[test]
    fn invalid_arguments_are_rejected_without_attaching() {
        let mut context = FileContext::new(0x30);
        assert_eq!(context.insert_alloc(0, 0, 0, 0), Err(FileMapError::Invalid));
        assert_eq!(
            context.insert_io(0x1000, 0, 0, 0, 0),
            Err(FileMapError::Invalid)
        );
        assert_eq!(
            context.insert_io(u64::MAX - 0x10, 0x100, 0, 0, 0),
            Err(FileMapError::Invalid)
        );
        assert_eq!(
            context.insert_io_scatter(0, 0x1000, 0, 0),
            Err(FileMapError::Invalid)
        );
        assert!(context.mapping().is_none());
        // A rejected insert does not consume the one context a file may have.
        assert_eq!(context.insert_io(0x4000, 0x1000, 0, 1, 6), Ok(()));
    }

    #[test]
    fn owner_survives_taking_the_mapping() {
        // `nv_rs_rmapi_close` reads the owner after the release path has taken
        // the mapping; the two are independent.
        let mut context = FileContext::new(0xb300);
        context.insert_io(0xe000_0000, 0x2000, 9, 2, 6).unwrap();
        assert_eq!(context.take().unwrap().key, 9);
        assert_eq!(context.owner(), 0xb300);
        assert!(context.mapping().is_none());
    }

    #[test]
    fn scatter_keeps_the_c_owned_pointer() {
        let mut context = FileContext::new(0x40);
        context.insert_io_scatter(0xdead, 0x9000, 3, 2).unwrap();
        let record = context.mapping().unwrap();
        assert_eq!(record.alloc_ptr, 0xdead);
        assert_eq!(record.io_bytes, 0x9000);
        assert!(record.is_io);
        assert_eq!(record.key, 0);
        assert_eq!(context.take().unwrap().alloc_ptr, 0xdead);
    }
}
