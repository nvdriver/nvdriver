use nv_rs_abi::NvStatus;
use nv_rs_core::rmapi::channel::NoEngine;
use nv_rs_core::rmapi::client::UserWrites;
use nv_rs_core::rmapi::gpu::CLASS_AMPERE_SMC_CONFIG_SESSION;
use nv_rs_core::rmapi::memory::{Extent, MappingContext, OsMemory, OsToken, RmSysCap};
use nv_rs_core::rmapi::node::{Call, ControlNode, ESC_ROLLBACK_SMC_ALLOC};
use nv_rs_core::rmapi::server::Caller;
use nv_rs_core::rmapi::slab::{RmAlloc, SlotStorage, VecStorage};
use nv_rs_core::rmapi::status;

struct TestAlloc;
struct TestSlots<T>(Vec<Option<T>>);
struct TestVec<T>(Vec<T>);

impl<T> SlotStorage<T> for TestSlots<T> {
    const EMPTY: Self = Self(Vec::new());
    fn as_slice(&self) -> &[Option<T>] {
        &self.0
    }
    fn as_mut_slice(&mut self) -> &mut [Option<T>] {
        &mut self.0
    }
    fn push_none(&mut self) -> Option<usize> {
        let idx = self.0.len();
        self.0.push(None);
        Some(idx)
    }
}

impl<T> VecStorage<T> for TestVec<T> {
    const EMPTY: Self = Self(Vec::new());
    fn as_slice(&self) -> &[T] {
        &self.0
    }
    fn as_mut_slice(&mut self) -> &mut [T] {
        &mut self.0
    }
    fn clear(&mut self) {
        self.0.clear();
    }
    fn try_push(&mut self, value: T) -> bool {
        self.0.push(value);
        true
    }
}

impl RmAlloc for TestAlloc {
    type Slots<T> = TestSlots<T>;
    type Vec<T> = TestVec<T>;
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct SmcAllocTrack {
    client: u32,
    object: u32,
    seq: u64,
}

unsafe extern "C" {
    fn rm_caps_ffi_reset_fds();
    fn rm_caps_ffi_fd_refcount(fd: u32) -> i32;
    fn rm_caps_ffi_esc_rollback_smc_alloc() -> u32;
    fn rm_caps_ffi_acquire(cap_kind: u32, cap_descriptor: u64, token_out: *mut u64) -> u32;
    fn rm_caps_ffi_release(token: u64);
    fn rm_caps_ffi_is_smc_alloc(
        command: u32,
        top_size: usize,
        top: *const u8,
        has_nested: bool,
    ) -> bool;
    fn rm_caps_ffi_record_smc_alloc(
        exec_rc: i32,
        top: *const u8,
        seq_le: *const u8,
        out: *mut SmcAllocTrack,
    );
    fn rm_caps_ffi_build_smc_rollback(
        copy_out_failed: bool,
        track: *const SmcAllocTrack,
        rb_top_out: *mut u8,
    ) -> bool;
}

struct BridgeOs;

impl OsMemory for BridgeOs {
    fn alloc_pages(
        &mut self,
        _: u32,
        _: u64,
        _: u64,
        _: bool,
        _: u32,
        _: i32,
    ) -> Result<OsToken, NvStatus> {
        Err(status::NOT_SUPPORTED)
    }
    fn free_pages(&mut self, _: u32, _: OsToken, _: u64, _: bool, _: u32) {}
    fn kernel_map(&mut self, _: u32, _: OsToken, _: u64) -> Result<(), NvStatus> {
        Err(status::NOT_SUPPORTED)
    }
    fn kernel_unmap(&mut self, _: u32, _: OsToken) {}
    fn user_map(&mut self, _: OsToken, _: u64, _: u32, _: u64, _: u32) -> Result<u64, NvStatus> {
        Err(status::NOT_SUPPORTED)
    }
    fn user_unmap(&mut self, _: OsToken, _: u64) {}
    fn match_offset(&mut self, _: OsToken, _: u64) -> Option<u64> {
        None
    }
    fn add_context(&mut self, _: &MappingContext) -> NvStatus {
        status::OK
    }
    fn lock_user_pages(&mut self, _: u64, _: u64, _: bool) -> Result<OsToken, NvStatus> {
        Err(status::NOT_SUPPORTED)
    }
    fn unlock_user_pages(&mut self, _: OsToken, _: u64, _: bool) {}
    fn lookup_user_io(&mut self, _: u64, _: u64) -> NvStatus {
        status::NOT_SUPPORTED
    }
    fn register_user_pages(&mut self, _: u32, _: OsToken, _: u64, _: bool) -> Result<OsToken, NvStatus> {
        Err(status::NOT_SUPPORTED)
    }
    fn unregister_user_pages(&mut self, _: u32, _: OsToken, _: u64) {}
    fn reserve_page_tables(&mut self, _: u32, _: u64, _: u64) -> NvStatus {
        status::OK
    }
    fn flush_gpu_cache(&mut self, _: u32) {}
    fn acquire_rm_cap(&mut self, cap: RmSysCap, cap_descriptor: u64) -> Result<OsToken, NvStatus> {
        let mut token = 0u64;
        let st = unsafe { rm_caps_ffi_acquire(cap as u32, cap_descriptor, &mut token) };
        if st == status::OK.0 {
            Ok(token)
        } else {
            Err(NvStatus(st))
        }
    }
    fn release_rm_cap(&mut self, token: OsToken) {
        if token != 0 {
            unsafe { rm_caps_ffi_release(token) };
        }
    }
    fn map_video(&mut self, _: u32, _: u64, _: u64, _: i32) -> Result<u64, NvStatus> {
        Err(status::NOT_SUPPORTED)
    }
    fn map_video_scatter(&mut self, _: u32, _: &[Extent], _: i32) -> Result<u64, NvStatus> {
        Err(status::NOT_SUPPORTED)
    }
    fn unmap_video(&mut self, _: u32, _: u64) {}
}

#[test]
fn c_and_rust_smc_cap_rollback_contract() {
    assert_eq!(
        unsafe { rm_caps_ffi_esc_rollback_smc_alloc() },
        ESC_ROLLBACK_SMC_ALLOC
    );
    unsafe { rm_caps_ffi_reset_fds() };

    let mut node = ControlNode::<8, 64, TestAlloc>::new();
    let mut os = BridgeOs;
    let mut eng = NoEngine;
    let caller = Caller {
        owner: 0x2001,
        pid: 200,
        admin: false,
        gpu_access: !0u32,
        pinned: false,
    };
    let mut writes = UserWrites::default();

    let mut root_top = [0u8; 0x30];
    root_top[12..16].copy_from_slice(&0x41u32.to_le_bytes());
    root_top[16..24].copy_from_slice(&1u64.to_le_bytes());
    let mut root_params = [0u8; 4];
    assert_eq!(
        node.execute_full(
            &mut os,
            &mut eng,
            &Call {
                caller,
                escape: 0x2b,
                control_node: true,
            },
            &mut root_top,
            &mut root_params,
            &mut [],
            &mut writes,
        ),
        0
    );
    assert_eq!(u32::from_le_bytes(root_top[40..44].try_into().unwrap()), 0);
    let cli = u32::from_le_bytes(root_top[8..12].try_into().unwrap());

    let run_c_guarded_smc_alloc = |node: &mut ControlNode<8, 64, TestAlloc>,
                                   os: &mut BridgeOs,
                                   eng: &mut NoEngine,
                                   handle: u32,
                                   copy_out_failed: bool|
     -> u32 {
        let mut top = [0u8; 0x30];
        top[0..4].copy_from_slice(&cli.to_le_bytes());
        top[4..8].copy_from_slice(&cli.to_le_bytes());
        top[8..12].copy_from_slice(&handle.to_le_bytes());
        top[12..16].copy_from_slice(&CLASS_AMPERE_SMC_CONFIG_SESSION.to_le_bytes());
        top[16..24].copy_from_slice(&1u64.to_le_bytes());
        assert!(unsafe { rm_caps_ffi_is_smc_alloc(0x2b, top.len(), top.as_ptr(), false) });

        let mut params = 3u64.to_le_bytes();
        let mut w = UserWrites::default();
        let rc = node.execute_full(
            os,
            eng,
            &Call {
                caller,
                escape: 0x2b,
                control_node: true,
            },
            &mut top,
            &mut params,
            &mut [],
            &mut w,
        );
        let st = u32::from_le_bytes(top[40..44].try_into().unwrap());
        let seq = if rc == 0 && st == 0 {
            let c = u32::from_le_bytes(top[0..4].try_into().unwrap());
            let o = u32::from_le_bytes(top[8..12].try_into().unwrap());
            node.classes.smc_session_seq(c, o).unwrap_or(0)
        } else {
            0
        };
        let seq_le = seq.to_le_bytes();
        let mut track = SmcAllocTrack::default();
        unsafe {
            rm_caps_ffi_record_smc_alloc(rc, top.as_ptr(), seq_le.as_ptr(), &mut track);
        }
        let mut rb_top = [0u8; 16];
        if unsafe { rm_caps_ffi_build_smc_rollback(copy_out_failed, &track, rb_top.as_mut_ptr()) }
        {
            let c = u32::from_le_bytes(rb_top[0..4].try_into().unwrap());
            let o = u32::from_le_bytes(rb_top[4..8].try_into().unwrap());
            let s = u64::from_le_bytes(rb_top[8..16].try_into().unwrap());
            assert!(node.rollback_smc_alloc(os, caller.owner, c, o, s));
        }
        st
    };

    // Simulated copy_to_user fault rolls back the session and drops fd 3 refcount back to 0.
    assert_eq!(run_c_guarded_smc_alloc(&mut node, &mut os, &mut eng, 0x10, true), 0);
    assert_eq!(unsafe { rm_caps_ffi_fd_refcount(3) }, 0);

    // Retry succeeds cleanly with refcount 1, and a second session hits STATE_IN_USE (0x61).
    assert_eq!(run_c_guarded_smc_alloc(&mut node, &mut os, &mut eng, 0x10, false), 0);
    assert_eq!(unsafe { rm_caps_ffi_fd_refcount(3) }, 1);
    assert_eq!(
        run_c_guarded_smc_alloc(&mut node, &mut os, &mut eng, 0x11, false),
        status::STATE_IN_USE.0
    );
    assert_eq!(unsafe { rm_caps_ffi_fd_refcount(3) }, 1);

    node.close_full(&mut os, &mut eng, caller.owner);
    assert_eq!(unsafe { rm_caps_ffi_fd_refcount(3) }, 0);
}
