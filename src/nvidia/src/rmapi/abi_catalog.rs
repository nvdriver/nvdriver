//! Canonical fingerprint input for the compiled RM API catalog.
//! This describes selected catalog metadata, not all wire layouts or behavior.
//! Fixed-width little-endian fields and length prefixes avoid Rust padding,
//! pointers, host endianness and ambiguous concatenations.
use super::abi::Tables;

pub fn visit(t: Tables, mut emit: impl FnMut(&[u8])) {
    emit(b"nvdriver:rm-catalog:v1\0");
    for methods in [t.methods, t.extra] {
        emit(&(methods.len() as u64).to_le_bytes());
        for m in methods {
            for v in [
                m.class,
                m.id,
                m.flags,
                m.access_right,
                m.param_size,
                m.handler,
            ] {
                emit(&v.to_le_bytes());
            }
        }
    }
    emit(&(t.ancestors.len() as u64).to_le_bytes());
    for (class, parents) in t.ancestors {
        emit(&class.to_le_bytes());
        emit(&(parents.len() as u64).to_le_bytes());
        for p in *parents {
            emit(&p.to_le_bytes());
        }
    }
    emit(&(t.resources.len() as u64).to_le_bytes());
    for r in t.resources {
        for v in [
            r.class,
            r.internal_class,
            r.parameter_size,
            u32::from(r.required),
            u32::from(r.multi_instance),
            u32::from(r.any_parent),
            r.flags,
            r.free_priority,
            r.required_rights_count,
        ] {
            emit(&v.to_le_bytes());
        }
        emit(&(r.parents.len() as u64).to_le_bytes());
        for p in r.parents {
            emit(&p.to_le_bytes());
        }
        emit(&(r.class_info_symbol.len() as u64).to_le_bytes());
        emit(r.class_info_symbol.as_bytes());
    }
}

/// Fingerprint the compiled interface definitions selected by the existing
/// owner, including both possible per-file legacy UVM overrides. This is a
/// definition fingerprint, not a record of which ioctl a client used, nor
/// a proof of every field's wire compatibility.
pub fn visit_selected(
    profile: Option<&crate::profile::DriverProfile>,
    mut emit: impl FnMut(&[u8]),
) {
    use crate::{
        gpu::gsp_rpc as rpc,
        rmapi::abi::{self, Abi},
        uvm::ioctl,
    };
    emit(b"nvdriver:compiled-interfaces:v2\0");
    let tables = match profile {
        Some(p) => Tables {
            methods: p.tables.methods,
            extra: &[],
            ancestors: p.tables.ancestors,
            resources: p.tables.resources,
        },
        None => abi::tables(Abi::R580),
    };
    visit(tables, &mut emit);
    emit(b"uvm-base\0");
    visit_routes(&ioctl::ROUTES, &mut emit);
    visit_routes(&ioctl::EXT_ROUTES, &mut emit);
    emit(b"uvm-file-overrides\0");
    visit_routes(
        &[
            ioctl::UVM_UNREGISTER_CHANNEL_ROUTE_615,
            ioctl::UVM_FREE_ROUTE_615,
        ],
        &mut emit,
    );
    macro_rules! words {
        ($($v:expr),+ $(,)?) => {
            $(emit(&($v as u64).to_le_bytes());)+
        };
    }
    emit(b"rpc-common\0");
    words!(
        rpc::RPC_HEADER_BYTES,
        rpc::RPC_HEADER_VERSION,
        rpc::RPC_SIGNATURE,
        rpc::RPC_RESULT_SENTINEL,
        rpc::RM_CONTROL_HEADER_BYTES,
        rpc::RM_ALLOC_HEADER_BYTES,
        rpc::FREE_PAYLOAD_BYTES,
        rpc::DUP_OBJECT_PAYLOAD_BYTES,
        rpc::ALLOC_ROOT_PAYLOAD_BYTES,
        rpc::ALLOC_MEMORY_HEADER_BYTES,
        rpc::MAP_MEMORY_DMA_PAYLOAD_BYTES,
        rpc::UNLOADING_GUEST_DRIVER_V1_BYTES
    );
    let Some(p) = profile else {
        emit(b"legacy-rpc\0");
        words!(
            rpc::MSG_ELEM_HEADER_BYTES,
            rpc::RPC_MAX_LENGTH,
            rpc::MSG_PAGE_BYTES,
            rpc::GSP_SET_SYSTEM_INFO_BYTES,
            rpc::GSP_POST_NOCAT_RECORD_MIN_BYTES
        );
        return;
    };
    emit(b"profile-overlay\0");
    emit(&(p.version.len() as u64).to_le_bytes());
    emit(p.version.as_bytes());
    visit_routes(p.uvm.routes, &mut emit);
    words!(p.uvm.removed.len());
    for c in p.uvm.removed {
        words!(*c);
    }
    words!(p.uvm.unregister_channel_client);
    emit(b"profile-layout\0");
    let q = &p.layout.queue;
    words!(
        q.command_queue_bytes,
        q.status_queue_bytes,
        q.element_hdr_bytes,
        q.element_size_min,
        q.element_size_max,
        q.header_align,
        q.element_align
    );
    let a = &p.layout.rm_args;
    words!(
        a.bytes,
        a.magic,
        a.size,
        a.flags,
        a.mq_flags,
        a.mq_shared_mem_pa,
        a.mq_pte_count,
        a.mq_cmd_queue_offset,
        a.mq_stat_queue_offset,
        a.mq_element_hdr_size,
        a.mq_element_size_min,
        a.mq_element_size_max,
        a.mq_header_align,
        a.mq_element_align,
        a.sr_init,
        a.gpu_instance,
        a.profiler,
        a.sysmem_heap,
        a.rm_state_monitor,
        a.bindata,
        a.vbios_override,
        a.magic_value,
        a.flag_in_pm_transition,
        a.flag_stack_in_dmem,
        a.mq_flag_encryption
    );
    let g = &p.layout.gmc;
    words!(
        g.max_rpc_size,
        g.gsp_init_max_response,
        g.err_invalid_command_id,
        g.err_request_size_too_large,
        g.err_request_size_too_small,
        g.err_max_response_size_too_small,
        g.err_internal_rm_error
    );
    let h = &p.layout.hs;
    words!(
        h.bytes,
        h.imem_phys_addr,
        h.dmem_phys_addr,
        h.ucode_imem_va,
        h.ucode_imem_pa,
        h.ucode_imem_size,
        h.ucode_dmem_va,
        h.ucode_dmem_pa,
        h.ucode_dmem_size,
        h.hs_sig_dmem_addr,
        h.engine_id_mask,
        h.ucode_id,
        h.dmem_va_invalid
    );
    let r = &p.layout.rm;
    words!(
        r.kgr_get_info_bytes,
        r.gr_info_index_max_subcontext_count,
        r.device_info_table_bytes,
        r.device_info_entries,
        r.device_info_entry_bytes,
        r.engine_info_type_rm_engine_type,
        r.engine_info_type_runlist,
        r.gr_get_info_v2_bytes,
        r.gr_get_info_v2_route,
        r.gr_info_max_size,
        r.gpu_info_max_list_size,
        r.channel_group_alloc_bytes
    );
    let c = &r.channel_alloc;
    words!(
        c.bytes,
        c.user_end,
        c.h_userd_memory,
        c.userd_offset,
        c.engine_type,
        c.cid,
        c.sub_device_id,
        c.instance_mem,
        c.userd_mem,
        c.ramfc_mem,
        c.mthdbuf_mem,
        c.h_phys_channel_group,
        c.internal_flags,
        c.error_notifier_mem,
        c.process_id
    );
    let d = &p.rusd;
    words!(
        d.shared_data_bytes,
        d.cmd_init,
        d.cmd_set_data_poll,
        d.cmd_get_supported_features,
        d.poll_interval_default_ms,
        d.poll_interval_tesla_ms,
        d.poll_interval_min_ms
    );
    emit(b"gmc-framing\0");
    words!(
        rpc::MCTP_MAGIC,
        rpc::MCTP_MAGIC_SEEN,
        rpc::MCTP_HEADER_VERSION_1,
        rpc::MCTP_MSG_HEADER_TYPE_VENDOR_PCI,
        rpc::MCTP_MSG_HEADER_VENDOR_ID_NV,
        rpc::NVDM_TYPE_RM_RPC,
        rpc::NVDM_TYPE_GMCAPI,
        rpc::MSG_ELEM_HDR_620_NO_ENC,
        rpc::MSG_ELEM_HDR_620_WITH_ENC,
        rpc::MSG_ELEM_620_ENC_OFFSET,
        rpc::MSG_ELEM_MAX_BYTES,
        rpc::GMCAPI_HEADER_BYTES,
        rpc::GMCAPI_HEADER_COMMAND_ID_MASK,
        rpc::GMCAPI_HEADER_COMMAND_FLAGS_RESPONSE
    );
    // Definitions compiled into this transport, not a claim that every
    // command is supported by every firmware or observed on hardware.
    emit(b"gmc-transport-v3\0");
    words!(
        crate::gpu::msgq_gmc::ELEMENT_SIZE_MIN,
        crate::gpu::msgq_gmc::ELEMENT_SIZE_MAX,
        p.major(),
        rpc::func::CONTINUATION_RECORD,
        rpc::RPC_MAX_LENGTH_620,
        rpc::RPC_MAX_LENGTH_620_ENCRYPTED,
        crate::gpu::ga10x_gsp::RPC_LARGE_MAX_RECORDS,
        crate::gpu::ga10x_gsp::RPC_STALE_SLOTS,
        rpc::gmcapi_cmd::GSP_INIT,
        rpc::gmcapi_cmd::EXEC_GENERIC_BOOTLOADER,
        rpc::gmcapi_cmd::EXEC_HS_BINARY,
        rpc::gmcapi_cmd::GSP_SUSPEND,
        rpc::gmcapi_cmd::GSP_RESUME_DONE,
        rpc::gmcapi_cmd::SCHED_CONTROL,
        rpc::gmcapi_cmd::SCHED_RC_DONE,
        rpc::gmcapi_cmd::SCHED_RC_RECOVER_RUNLIST,
        rpc::gmcapi_cmd::MMU_FAULT_QUEUED,
        rpc::gmcapi_cmd::GR_GET_GOLDEN_CTX_IMAGE_INFO,
        rpc::gmcapi_cmd::GR_COPY_GOLDEN_CTX_IMAGE
    );
}

fn visit_routes(routes: &[crate::uvm::ioctl::Route], mut emit: impl FnMut(&[u8])) {
    emit(&(routes.len() as u64).to_le_bytes());
    for r in routes {
        emit(&r.command.to_le_bytes());
        emit(&(r.name.len() as u64).to_le_bytes());
        emit(r.name.as_bytes());
        emit(&(r.size as u64).to_le_bytes());
        emit(&(r.status as u64).to_le_bytes());
        emit(&[u8::from(r.needs_va_space), u8::from(r.heap)]);
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use crate::rmapi::{
        abi::{self, Abi},
        control_table::ControlMethod,
    };
    use std::vec::Vec;

    fn encode(t: Tables) -> Vec<u8> {
        let mut out = Vec::new();
        visit(t, |b| out.extend_from_slice(b));
        out
    }

    #[test]
    fn canonical_format_has_domain_and_length_boundaries() {
        static M: [ControlMethod; 1] = [ControlMethod {
            class: 0x1020304,
            id: 2,
            flags: 3,
            access_right: 4,
            param_size: 5,
            handler: 6,
        }];
        let a = encode(Tables {
            methods: &M,
            extra: &[],
            ancestors: &[],
            resources: &[],
        });
        let mut expected = b"nvdriver:rm-catalog:v1\0".to_vec();
        expected.extend_from_slice(&1u64.to_le_bytes());
        for v in [0x1020304u32, 2, 3, 4, 5, 6] {
            expected.extend_from_slice(&v.to_le_bytes());
        }
        expected.extend_from_slice(&[0; 24]);
        assert_eq!(a, expected);
        assert_ne!(
            a,
            encode(Tables {
                methods: &[],
                extra: &M,
                ancestors: &[],
                resources: &[]
            })
        );
    }

    #[test]
    fn compiled_catalogs_are_deterministic_and_distinct() {
        let a = encode(abi::tables(Abi::R580));
        assert_eq!(a, encode(abi::tables(Abi::R580)));
        assert!(a.len() > 40_000);
        for profile in crate::profile::PROFILES {
            let t = &profile.tables;
            let make = || Tables {
                methods: t.methods,
                extra: &[],
                ancestors: t.ancestors,
                resources: t.resources,
            };
            let b = encode(make());
            assert_eq!(b, encode(make()));
            assert_ne!(a, b);
        }
    }

    #[test]
    fn selected_definition_fingerprints_include_uvm_and_profile_layouts() {
        let encode_selected = |p| {
            let mut bytes = Vec::new();
            visit_selected(p, |b| bytes.extend_from_slice(b));
            bytes
        };
        let mut seen = std::vec![encode_selected(None)];
        for p in crate::profile::PROFILES {
            let a = encode_selected(Some(p));
            assert_eq!(a, encode_selected(Some(p)));
            assert!(a
                .windows(b"profile-layout\0".len())
                .any(|w| w == b"profile-layout\0"));
            assert!(seen.iter().all(|b| *b != a));
            seen.push(a);
        }
        for a in seen {
            assert!(a
                .windows(b"UVM_UNREGISTER_CHANNEL".len())
                .any(|w| w == b"UVM_UNREGISTER_CHANNEL"));
            assert!(a.windows(b"UVM_FREE".len()).any(|w| w == b"UVM_FREE"));
        }
    }

    #[test]
    fn selected_gmc_transport_v3_has_exact_versioned_word_sequence() {
        use crate::gpu::{ga10x_gsp, gsp_rpc as rpc, msgq_gmc};
        let marker = b"gmc-transport-v3\0";
        let encode = |p| {
            let mut bytes = Vec::new();
            visit_selected(p, |b| bytes.extend_from_slice(b));
            bytes
        };
        let legacy = encode(None);
        assert!(legacy.starts_with(b"nvdriver:compiled-interfaces:v2\0"));
        assert!(!legacy.windows(marker.len()).any(|w| w == marker));
        for p in crate::profile::PROFILES {
            let bytes = encode(Some(p));
            assert!(bytes.starts_with(b"nvdriver:compiled-interfaces:v2\0"));
            let start = bytes
                .windows(marker.len())
                .position(|w| w == marker)
                .unwrap();
            let words: [u64; 19] = [
                u64::from(msgq_gmc::ELEMENT_SIZE_MIN),
                u64::from(msgq_gmc::ELEMENT_SIZE_MAX),
                u64::from(p.major()),
                u64::from(rpc::func::CONTINUATION_RECORD),
                rpc::RPC_MAX_LENGTH_620 as u64,
                rpc::RPC_MAX_LENGTH_620_ENCRYPTED as u64,
                ga10x_gsp::RPC_LARGE_MAX_RECORDS as u64,
                ga10x_gsp::RPC_STALE_SLOTS as u64,
                0x10001,
                0x10002,
                0x10003,
                0x10004,
                0x10005,
                0x30001,
                0x30002,
                0x30003,
                0x40001,
                0x50001,
                0x50002,
            ];
            let expected: Vec<u8> = words.into_iter().flat_map(u64::to_le_bytes).collect();
            assert_eq!(&bytes[start + marker.len()..], expected.as_slice());
        }
    }

    #[test]
    fn route_serialization_distinguishes_wire_size_status_and_flags() {
        use crate::uvm::ioctl::Route;
        let route = Route {
            command: 42,
            name: "fixture",
            size: 16,
            status: 8,
            needs_va_space: true,
            heap: false,
        };
        let encode = |r| {
            let mut b = Vec::new();
            visit_routes(&[r], |v| b.extend_from_slice(v));
            b
        };
        let base = encode(route);
        for changed in [
            Route {
                command: 43,
                ..route
            },
            Route {
                name: "fixture2",
                ..route
            },
            Route { size: 24, ..route },
            Route {
                status: 12,
                ..route
            },
            Route {
                needs_va_space: false,
                ..route
            },
            Route {
                heap: true,
                ..route
            },
        ] {
            assert_ne!(base, encode(changed));
        }
    }
}
