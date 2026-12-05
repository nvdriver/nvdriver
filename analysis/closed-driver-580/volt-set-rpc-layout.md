# VOLT_SET_VOLTAGE (func 2): RPC layout from the stock 580.178.04 object

Disassembly of the unstripped original object
(`/usr/src/nvidia-580.178.04/nvidia/nv-kernel.o_binary`, symbol
`_nv060974rm` at `0x9c5f20`) on 2026-12-03. This is the first direct look
at how stock builds the SET_VOLTAGE RPC, after the local silicon showed a
PCIe AER on the first SET (window15).

## `_nv060974rm` — RPC construction

Arguments: `rdi` = RM device, `rsi` = PMU object, `edx` = client id,
`rcx` = pointer to an input struct.

```
9c5f94  mov (%rbx),%eax          ; eax = input[0]        (u32)
9c5f96  lea 0x18(%rbp),%rdi      ; dest = rpc + 0x18
9c5f9f  lea 0x4(%rbx),%rsi       ; src  = input + 4
9c5fa3  mov $0x18,%ecx           ; rep movsq x24 = 0xC0 bytes
9c5fa8  mov %r14b,0x10(%rbp)     ; rpc[0x10] = client (byte, from edx)
9c5fac  rep movsq                ; copy 0xC0 payload bytes
9c5fb4  mov %eax,0x14(%rbp)      ; rpc[0x14] = input[0] (u32)
9c5fc7  mov %ax,0x0(%rbp)        ; 0xe00 -> rpc[0]=0x00, rpc[1]=0x0e (unit)
9c5fdf  movb $0x2,0x2(%rbp)      ; rpc[2] = func 2
9c5fcf  mov $0xd8,%ecx           ; RPC length 0xd8
```

So the request is:

| offset | value |
|---|---|
| `+0x00` | `0x00` |
| `+0x01` | `0x0e` (unit VOLT) |
| `+0x02` | `0x02` (func SET_VOLTAGE) |
| `+0x10` | client id (byte) |
| `+0x14` | `input[0]` (u32) |
| `+0x18..0xd8` | verbatim memcpy of `input+4`, 0xC0 bytes |

The driver's builder (`pmu_volt::init_volt_set_voltage_rpc`) writes
`rail_idx` at `+0x18`, then the target uV at `+0x1c` and again at `+0x20`.
That shape is **not** the stock one: stock forwards a 0xC0-byte caller
struct and only `input[0]` reaches `+0x14`. The field at `+0x14` and the
meaning of the 0xC0-byte payload are still unknown.

## Call chain found

```
_nv014814rm (0x8ac780)   ; skips when params[0]-0xe <= 1 (commands 0xE/0xF)
  -> _nv050311rm (0x85ac90)  ; dispatcher on *(u32*)r8: cases 1,3,5,7,9,0xa
       case 9 (0x85aea8):
         _nv060974rm(rm, pmu, client=1, rcx = r8 + 0x1c)
```

`client = 1` matches `VOLT_CLIENT_PERF_CORE_VF_SEQ` (`0x01`), so the client
byte is right. The params at `r8+0x1c` are still to be decoded; the
dispatcher passes them straight through to the RPC.

Second caller: `_nv014808rm` (0x894980) passes `rdx+0x154c` (a 0xC4-byte
struct: u32 + 0xC0) — likely the cached rail request object.

## Evidence from window15 (2026-12-03, 19:16 UTC)

With the copy-out skipped, all nine PMU groups returned status 0, then:

```
GV100 PMU VOLT load=0x0 get=0x0 set=0xd6 uv=718750->768750
  vid0_pwm1=0x43->0xffffffff
PMU CMDSTEP unit=0xe func=0x2 step=15 status=0x56
PMU RXFAIL reason=1 ... head=8 tail=15
nvidia_rs: PCIe AER error detected (state=1)
```

`load=0`, `get=0` => DEVICE/RAIL/POLICY and VOLT_LOAD are correct; the GPU
was healthy. The first SET then took the GPU off the PCIe bus (all BAR0
reads became `0xffffffff`, CPUCTL `0x400e0100`, EXCI 0). This is a
rail-level event, not a PMU ucode exit — consistent with the PMU
interpreting the 0xC0-byte payload as a different structure than the
driver writes.

Do **not** repeat the SET on live silicon until the payload layout is
known (stock bytes, ucode func-2 handler, or a decoded caller struct).

## SET is reachable: the `+0x460` callback

The earlier "dead code" conclusion in this file was **wrong**. It counted
only relocations that name the symbol; the reference that matters is
section-relative and unnamed. At file offset `0x8ac84f`, `_nv050320rm`
(nm `0x8ac810`) stores `_nv014814rm` (nm `0x8ac780`) into `obj+0x460`:

```
00000000008ac84f  R_X86_64_32S  .text + 8ac780
```

So `_nv014814rm` is installed as a callback at `+0x460` of a 0x470-byte
object created by `_nv050320rm` (call site `0x856a4a` in `_nv050321rm`).
The handler path is `_nv014814rm` -> `_nv050311rm` case 9 (`0x85aea8`,
`edx=1`, `rcx=&r8+0x1c`) -> `_nv060974rm`; the second caller
`_nv014808rm` (`0x8949c6`) passes `obj+0x154c` (u32 + 0xC0).

Cool3reeze's VFIO trace of stock 580.178.04 confirms the path runs during
board initialisation (issue #136, comment 7390853459): unit `0x0e` func
`0x02` is sent three times, first at command #259, heap `0xec`
(`0x14 + 0xd8`), with `+0x10=1`, `+0x14=1`, `+0x1c=737500` (uV). It
follows #257 (unit `0x0e` func 5, same size/leading fields) and #258
(unit `0x0d` func `0x0b`).

The three SETs are consistent with a voltage ramp: this driver's
`next_volt_step_uv` also emits three SETs for 718750 -> 768750 uV in
25 mV steps. The open item is therefore the 0xC0 caller struct and the
ordering, not reachability.

## Consequence for window15

Window15 sent SET immediately after VOLT LOAD/GET, before the THERM
(unit `0x14`, commands 22-29), CLK (unit `0x0d`, commands 30-37) and
PERF (unit `0x13`, command 38) prefix, and long before stock's #259.
The AER is more likely the PMU's func-2 handler running without those
objects than a malformed RPC. Next work: recover the caller struct and
the Therm/Clock prefix; do not repeat SET on silicon until both are in.
