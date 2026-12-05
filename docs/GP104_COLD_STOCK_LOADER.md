# GP104 cold stock PMU loader evidence

The physical VFIO trace from the P104-100 (10de:1b87, subsystem 10de:1237)
running NVIDIA 580.178.04 has gzip SHA-256
e9282fb5c70cd77609d235b6cc4bccdb246873f0c52a081360636ad3c21ee379.
The comparison is against the source at 6ee3a68 and the live board PROM
dump with SHA-256 d7129f46b21c6c1b387a6bdeac3515d3a7bf979741ad7752fad31e8672e5ac1f.

## Physical order

All times are guest trace times. The control reported POST/CSTATUS 0/0
before insmod and before CUDA. During CUDA the following happened.

| Trace lines | Stock observation |
| --- | --- |
| 107710–107784 | POST zero, PMU reset/scrub, interrupt mask and transfer selectors 0x10ae00–10ae10 set to 4,0,4,5,6. DMACTL goes 1 to 0 and 0x10ae24 goes 0x110 to 0x190. |
| 107786–107807 | DMEMC 0x01000000, then 21 words in DMEMD. This matches the shape of the 84-byte RM_FLCN_BL_DMEM_DESC. |
| 107808–107939 | HWCFG 0x400e0100, IMEMC 0x0100fe00, tags 0x100/0x101, then a total of 128 IMEMD words. |
| 107940–110467 | BOOTVEC 0x10000 at 5.940130 s, CPUCTL read 0x10 then write 0x12, then polls until HALTED at 5.960060 s. |
| 110468–110577 | IRQ clear 0x10, POST read 2 at 5.960072 s, intervening register accesses, first CSTATUS read 0x208 at 5.961946 s. |
| 593999 onward | SEC2 BOOTVEC 0xfd00 at 8.780211 s. The later PMU/FBQ start uses BOOTVEC 0x5e00. |

The trace's DMEM descriptor selects ctxDma 4, nonsecure code offset/length
0/0x100, secure code offset/length 0x100/0x3d00, entry zero, and a
0x5400-byte data span. The observed address fields are specific to this attempt
and are unsuitable as
allocation inputs. The trace has no mapping-to-source-data evidence for
these DMA inputs.

## Loader selection and distinction from the existing PIO route

In the pinned stock ELF, _nv052066rm returns .rodata+0x25c80,
canonical bundle 0x11432e0. Tag 0x12 (descriptor 0x114fb00) declares
entry/tag 0x100 and a 512-byte load. Tag 0x23 (descriptor 0x114fb18)
decodes to 768 bytes. Its first 512 match the complete IMEM port stream
byte for byte, SHA-256
0b5433d05443e7c91363b3cd873619602b00845f1b3b0f42d67ae35dee282851.
The decoded tag 0x23 of 0x1143308 in the existing gp10x pack differs.
The matching loader is shared with the existing acr_unload.rs launcher.
The match establishes the loader, not the identity or purpose of the
main program fetched by that loader.

gp104_devinit.rs instead consumes BIT p app 4 / target 1 from this
board's VBIOS. Its boot/code/data lengths are 0x100/0x3c30/0x500,
boot destination and entry are zero, secure code starts at 0x100,
and the ROM argument pointer is 0x58. The existing private route PIOs
these images and ROM tables/scripts, seeds mailbox 0x5000, starts
CPUCTL with 2, and waits for mailbox bit 0x2000 and POST. The stock
capture demonstrates a host-DMA descriptor and HALTED path before
POST. It does not show that the board-ROM method fails or establish
whether stock's DMA code is derived from the same signed ROM app.

The private path requires PCI Bus Master clear in gp104_cold.c and is
quarantined once consumed. The normal pre-GSP path in adapter_start.rs
samples CSTATUS before ACR, runs the legacy ACR and FECS probe, then
retries capacity before runtime/USERD admission. It does not call either
early GP104 DEVINIT route. gp104_preflight.rs separately requires a
matching real capacity before WPR scratch registration.

## Stock producers resolved offline

The exact 580.178.04 ELF and board PROM identify the early stock path as
the VBIOS DEVINIT host-DMA route. The evidence combines real trace
ordering, relocated call sites, and replay of the original routines
on the pinned board ROM.

| ELF .text call sites | Resolved behavior |
| --- | --- |
| 0x263ae1, in _nv037435rm | Calls _nv000287rm to decode BIT p app 4 / target 1 and populate object ROM fields. |
| 0x25b6b6, in _nv060116rm | Calls _nv000288rm to allocate and fill the two buffers. |
| 0x2ab486, 0x2ab49f, 0x2ab4d1, 0x2ab567 | _nv000288rm calls _nv059907rm twice, then _nv043738rm for the two CPU mappings. The allocator calls _nv043694rm and _nv043691rm and sets descriptor owner tag 0xa6. The packer unmaps each CPU view with _nv043772rm. |
| 0x26a3aa, in _nv000283rm | Calls _nv000286rm. Earlier GPU+0x780 is consistent with _nv031068rm, which emits the exact writes 0x1100=0xe and 0x9084=0 seen at trace lines 107712–107713. |
| 0x2ab1e2, 0x2ab1f9, 0x2ab29b | _nv000286rm uses _nv043721rm on VBIOS slots 0x1670 and 0x1678, fills the descriptor, and calls PMU+0x2e0. Selector 0x1f binds that slot to _nv052043rm and PMU+0x370 to loader getter _nv052066rm. |

The relocated _nv006018rm binds GP104 selector 0x1f VBIOS+0x138 to
_nv060150rm, which returns zero with no work. Selector 0x23 gives the
_nv060152rm command-0xe query from gpu-acr-level8-fix-validation.json.
Although both selectors expose _nv060146rm at +0x180, the GP104 query
callback does not dispatch it. The physical succession at lines
110467–110577 is HALTED, IRQ clear, POST and first CSTATUS, with no
scratch-5 or PMU DMEM reply reads between HALTED and CSTATUS. The trace
has no CPU call stack. _nv030186rm and _nv000790rm both have a direct
call to _nv000283rm, so the top-level caller remains unobserved.

In Unicorn, actual _nv000287rm and _nv000288rm selected the following
source spans from the exact PROM and packed them into fixture mappings.
The EFI image preceding the logical descriptor explains the 0x10800
difference between its logical and physical offsets.

| Buffer | Observed ROM inputs and final size |
| --- | --- |
| Code | Physical PROM 0x29550 for 0x3d30 bytes, then padding to 0x3e00. SHA-256 07ee499f3b38da4138a1218aeb7fdd4cecb264b148e630d2bc6a51355482350e. |
| Data | Physical PROM 0x2d280 for 0x500 bytes, tables at 0x4972 for 0x600 and scripts at 0x8453 for 0x48cd. App-3 boot status at DMEM+0x2f8 is cleared and the buffer is padded to 0x5400. SHA-256 71df5d1383f15794d320dac471aeb031396c514fb6c214c0eb6136fc8d72089a. |

The original _nv000286rm replay used synthetic DMA addresses and
matched the observed physical descriptor's initialized signature
and non-address layout fields. It invoked the fixture at the selected
PMU+0x2e0 target with DMA index 4 and image type 0xb. The first 16 bytes
and the final two words are outside the fields initialized by
_nv000286rm on this path and are excluded from the comparison. The
existing Rust parse/pack path reproduces the same code and data buffers
byte for byte in the board ROM test. The host DMA payload bytes were
not sampled on hardware.

## Remaining prerequisite for a live port

Prove the two DMA mappings and ownership transitions under the private
GP104 owner. The current Bus Master clear contract needs a separate,
bounded DMA admission and retirement design through HALTED, POST and
capacity verification. If completion or detach is ambiguous, keep the
mappings quarantined. No firmware or runtime behavior changes in this
offline comparison.

~~~sh
python3 -O tools/check_gp104_cold_stock_loader.py \
  --capture "$CAPTURE" --rom "$BOARD_ROM" --stock-object "$STOCK_OBJECT"
# Run with Unicorn available on PYTHONPATH and NV_KERNEL_O_BINARY
# pointing to the same pinned object as STOCK_OBJECT.
python3 -O tools/check_gp104_cold_stock_source.py \
  --capture "$CAPTURE" --rom "$BOARD_ROM" --stock-object "$STOCK_OBJECT"
NV_RS_P104_BOARD_ROM="$BOARD_ROM" cargo test --offline -p nv-rs-core \
  gpu::gp104_devinit::tests::p104_board_rom_offline -- --ignored --exact
~~~
