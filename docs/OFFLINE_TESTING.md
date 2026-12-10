# Offline testing

Host-only tests that need no GPU and no loaded module. They run as part of `cargo test --workspace`.

## Fake GSP (page-ring transport)

```sh
cd src/nvidia && cargo test -p nv-rs-core --lib fake_gsp
```

Code: `src/nvidia/src/gpu/fake_gsp.rs` (model) and `fake_gsp/tests.rs` (tests), `#[cfg(test)]` only.

### What is modelled

- `LegacyGsp` plays GSP-RM's side of the page-ring transport in `gpu::gsp_transport`
  (`send_rpc`, `recv_rpc`, `send_rpc_fragmented`, `recv_rpc_reassembled`,
  `wait_for_rm_init_done`): the `NV_PGSP_QUEUE_HEAD` / `CMDQ_TAIL` / `QUEUE_TAIL` / `MSGQ_TAIL`
  registers of queue 0, a small wrapping ring, multi-page elements. It decodes every element
  the driver publishes (XOR checksum, element count, sequence) and records violations, and it
  writes replies, including ones split into `CONTINUATION_RECORD`s, into the status ring.
- Faults: a reply with a bad checksum, a full command ring, a continuation record with a
  skipped RPC sequence, a reply cut short after its primary packet, a `GSP_INIT_DONE` that never
  comes or carries an `rpc_result`.

### What the tests pin

The tests pin what master's transport does today. Three of the statuses are master's own and
differ from stock 580.178.04 CPU-RM; they are pinned so that a change is noticed, not because
they match stock. Stock references are to the open-gpu-kernel-modules 580.178.04 sources:
`message_queue_cpu.c` and `kernel_gsp.c` in `src/nvidia/src/kernel/gpu/gsp/`, `rpc.c` in
`src/nvidia/src/kernel/vgpu/`, `nvstatuscodes.h` in `src/common/sdk/nvidia/inc/`.

- A status element with one payload byte flipped (headers still valid) fails the XOR checksum,
  is refused with `0x2f`, and the driver's tail does not move. **Differs from stock:** master
  returns `0x2f` (`NV_ERR_INVALID_LOCK_STATE`, `nvstatuscodes.h:76`) without consuming the
  element. Stock `GspMsgQueueReceiveStatus` reads it up to three times, returns
  `NV_ERR_INVALID_DATA` (`0x25`) and marks it consumed (`message_queue_cpu.c:615`, `:685-688`,
  `:772-782`).
- A full command ring refuses the RPC with `NV_ERR_INSUFFICIENT_RESOURCES` (`0x1a`) and the
  sequence counter does not advance. **Differs from stock:** stock `GspMsgQueueSendCommand`
  waits up to 1 s per element for space, then returns `NV_ERR_BUSY_RETRY` (`0x03`,
  `message_queue_cpu.c:522-556`), which the RPC layer turns into `NV_ERR_GENERIC` for its caller
  (`rpc.c:1884`). Stock's queue counter stays (`:588`), but its RPC header sequence has already
  advanced (`kernel_gsp.c:405`); master uses one counter for both.
- A large request goes out as a primary packet plus `CONTINUATION_RECORD`s; a split reply is
  reassembled; a continuation record whose RPC header sequence is skipped (the element's own
  `seq_num` stays in order) is refused (`0x25`); a reply cut short times out (`0x65`).
  **The `0x25` differs from stock:** stock logs a continuation record with the wrong RPC
  sequence as an unexpected event, drops it and keeps waiting until `NV_ERR_TIMEOUT`
  (`rpc.c:2171`, `kernel_gsp.c:1814-1820`, `:1648-1658`). The timeout status (`0x65`) is the
  same as stock's.
- `wait_for_rm_init_done` times out without `GSP_INIT_DONE` and returns the `rpc_result` that
  `GSP_INIT_DONE` carries. Same as stock `kgspWaitForRmInitDone_IMPL` (`kernel_gsp.c:5266-5273`).

### What is NOT modelled

- Real GSP-RM behaviour. Statuses, reply sizes and ordering are chosen by the test; they only
  exist on hardware. A passing test means the driver handles that wire behaviour, not that
  GSP-RM produces it.
- Stock's receive-side element sequence check (`seqNum` against its receive counter,
  `message_queue_cpu.c:693-717`). Master's `recv_rpc` has no such check, so the model does not
  exercise one.
- The 620 MCTP+NVDM element on the same rings (`send_rpc_620`, `recv_rpc_620`,
  `send_rpc_fragmented_620`), which `gsp_bringup` uses when `gsp_abi` is 620. The element has
  no checksum (`unpack_message_620`).
- The kernel crate: `gsp_bringup::GspRpcEngine`, DMA allocation and coherency, session
  teardown, interrupts, timing, the CPU sequencer and boot (`execute_gsp_boot`), and the GA10x
  runtime's own queues (`ga10x*.rs`). Their GMCAPI-generation queue library and GMCAPI/NVKV exchange are
  checked separately, in two steps:
  - *Generated reference vectors.* The oracle tools (`tools/oracle_gmc_*.py`, `tools/gmc_facts.py`) compile
    NVIDIA's sources of a release (`msgq.c`, the GMCAPI dispatch, the NVKV and static-info code, the HS-binary
    loader) and record their behaviour as `src/nvidia/src/profile/v<release>/vectors/*.rs`.
    `tools/driver_profile.py add` generates them for each profile's release (`docs/DRIVER_PROFILES.md`). They
    are data only: generating them for a release tests nothing by itself.
  - *Rust test coverage* (`cargo test -p nv-rs-core gmc`, `cargo test -p nv-rs-core nvkv`):
    - every profile (615.71.09, 620.85.02, 621.73.03, through `profile::with_profiles!`): the GMCAPI event,
      request, and drain steps of `vectors/gmcapi.rs` (`gmcapi_events_and_drains_match_every_profile`) and the
      system-info calls of `vectors/sysinfo.rs` (the `gsp_gmc` tests), each replayed under its own profile;
    - **615.71.09** (`profile/v615_71_09/vectors/`, included by path; byte-identical to 620.85.02 and
      621.73.03): `gmcapi_matches_reference_trace`, `msgq_gmc`, and the `nvkv` / `hs_binary` / `static_info`
      vectors.

## 621.73.03 firmware and Ada boot layout

`ada_wpr2_layout_uses_the_selected_release_heap` runs the production layout and WPR metadata builders
with the same 24 GiB AD102 inputs under 580, 615, 620 and 621. It checks the firmware heap size and the
addresses passed to Booter Load. The real GSP image and Radix3 checks take the extracted 621 firmware directory.

```sh
NV_RS_GMC_FIRMWARE_DIR=/path/to/extracted-621/firmware \
  cargo test -p nv-rs-core --lib real_621_ada_firmware_parses_and_sizes -- --ignored
```

Compare the two firmware SHA-256 digests with `analysis/driver-profiles/621.73.03/sources.json`.
The test checks the embedded release, AD102 signature section size, and Radix3 page counts for the GSP image
and the external ucode bundle. To compare the boot files, run `tools/extract_gsp_boot_ucode.py --chip ad102`
on the extracted `kernel-open/nvidia/nv-kernel.o_binary` with `--out-dir` pointing into `target/`, then compare
the resulting files with the SHA-256 digests in `tools/ada_single_gpu_trial.sh`.

[D] Extraction from the stock 580.178.04 and 621.73.03 packages produced identical bootloader and scrubber files.
Both SEC2 Booters have different signed images (`ec5bcd117e18166c…` and `0745087776b7548e…` for the 621 Load
and Unload files), with different image sizes and signature offsets. The extractor uses the `-580.bin`
suffix for both releases. Keep each release in a separate output directory.

The production parser accepts both releases' Booters, and both signature slots fit the declared patch ranges.
The 621 trial currently uses the 580 Booters. SEC2 authentication and compatibility of that combination
remain unverified.

## Fuzz / property tests

`src/nvidia/src/rmapi/fuzz_tests.rs` (seeded xorshift, no extra dependencies):

```sh
cd src/nvidia && cargo test -p nv-rs-core --lib fuzz_
NV_RS_FUZZ_ITERS=30 cargo test -p nv-rs-core --lib fuzz_   # random payloads per case (default 2); scales the codec rounds too
```

- **Control sweep**: every exported method of `control_table::METHODS` (plus unknown, null and
  deprecated-converter commands) goes through `ControlNode::prepare` + `execute` as
  `NV_ESC_RM_CONTROL`, on a client, device, subdevice and BinaryApi object of a modelled GV100.
  Sizes: declared, 0, declared±1, `MAX_PARAMS+1`; payloads zero / 0xff / random; random flags.
  Asserts: no panic, status defined (`< 0x80`, a `NV_WARN_*` in `0x1xxxx`, or `0xffff`),
  copy plan `<= MAX_PARAMS`, and an identical transcript hash for the same seed.
- Other tests: `execute` with a block of the wrong length is refused (no panic, a defined
  status other than OK), repeated calls do not regain OK after a refusal, oversized plans are
  capped.
- **Codec properties**: PTE encode/decode round trip and canonical decode (all architectures
  and page sizes), PDE/leaf-plan never panic, GSP message pack/unpack round trip plus
  single-bit corruption detection, RM control/alloc header round trips, and random-byte
  decoders that must not panic (CrashCat packets, the GA10x `GspStaticConfigInfo` parser
  `ga10x_gsp::parse_static_info`, the GMCAPI NVKV walker `nvkv::decode` and
  `gsp_gmc::decode_static_info`).
