# Quadro RTX 8000 (TU102): CUDA with a 256 MiB BAR1 in VFIO

**2026-12-16 to 2026-12-17.** With dynamic BAR1, both Quadro RTX 8000s
passed native CUDA and transfer checks in a single guest. Before the fix,
the guest stopped at CUDA context creation on the first card. This is a
compute result, not a test of display, graphics, peer access or four-way CUDA.

## Test system

| Component | Configuration |
| --- | --- |
| Host | Four Quadro RTX 8000s in two NVLink pairs; Linux `6.8.0-151-generic` |
| Cards passed through | GPUs 2 and 3, `67:00.0` and `68:00.0` (boot VGA), guest `03:00.0` and `04:00.0`. GPUs 0 and 1 were excluded from the nvdriver runs. |
| GPU | TU102, PCI `10de:1e30`, subsystem `10de:129e`, 48 GiB VRAM and 256 MiB BAR1 per card |
| Guest | QEMU/KVM q35, 8 GiB RAM, 128 GiB PCI hole, both cards with companion functions, ROM BAR disabled |
| Driver | NVIDIA 580.196.07 userspace; nvdriver parameters `driver_version=580.196.07 gsp_abi=580` |

The hardware build was a working tree based on `03826fc64a2b23adf9fb3eda33d032143a44790d`
with the dynamic BAR1 change. Tested `nvidia_rs.ko` SHA-256:
`ea91b9d71c26311b03b9fa6ed3ce3715dcb9c6a9a0072055d41ce5a42b8d4307`.
The PR was subsequently based on newer upstream code. The silicon results
below describe that specific binary, not a retest of the rebased build.

## Why context creation failed

Both cards booted GSP-RM, but the client heap began at `0x11f40000`,
above the end of the identity window (`0x10000000`, exclusive). No client
page could be probed through an identity mapping. Keeping BAR0 access alone
let initialization proceed but did not provide a CPU aperture for CUDA.
The first failing guest logged:

```text
ga10x: BAR1 window: no probe page in BAR1 and the client heap; VRAM via BAR0 (bytes, client base) 10000000 11f40000 0 0
nvidia_rs: rt RM_MAP_MEMORY handle=0x5c00001f status=0x1f
cuCtxCreate: CUDA status 1
```

The log did not identify the failing allocation's offset or size. The fix
maps VRAM pages on demand under the GSP-provided root rather than treating
their physical offsets as BAR1 offsets. It checks the mapping in both
directions using a private page before allowing client mappings.

## Results on the physical pair

**nvdriver:** The guest selected each card by PCI address and ran an
`sm_75` native kernel, vector addition and byte-checked transfers. Both
passed. The runner retained rates for **only the last card** (`04:00.0`):
563.18 GB/s device-to-device, 12.10 GB/s pinned host-to-device and
13.15 GB/s device-to-host. These are not NVLink or aggregate rates.
Both the CUDA and inference guests exited successfully, unloaded the module
and left the host devices on VFIO.

**Qwen4-35B-A3B UD-Q4_K_M** (two GGUF shards), llama.cpp `e2dd959`,
CUDA 13.4 build targeting `sm_75`. Each guest ran
`llama-bench -m <first-shard.gguf> -ngl 99 -sm layer -p 512 -n 128 -r 3 -o json`.

| Driver in guest | Prompt processing, 512 tokens (tok/s) | Generation, 128 tokens (tok/s) |
| --- | ---: | ---: |
| [T] NVIDIA 580.196.07 | 1,097.26 | 79.33 |
| nvdriver with dynamic BAR1 | 1,641.93 | 82.06 |

These are means from three repetitions in **one invocation per driver**.
The workload digest, userspace, kernel and VM settings matched, but the
checkouts differed. The runs did not retain variance, verify layer placement
or hash the model shards. The rates do not establish a driver speedup.
`llama-bench` measured throughput, not generated token equality.

## Qwen4-35B-A3B: separate hardware-build check

This comparison covers one prompt on the earlier hardware build only.
It does **not** validate token equality on the rebased PR or the teardown
changes made during review. The pre-fix driver could not create a CUDA
context, so the reference was stock NVIDIA.

Both guests used the same llama.cpp probe, a 512-token context, an equal
layer split, a 64-token generation limit and this raw prompt (no chat template):

```text
Complete the sequence with the next 20 integers, separated by commas:
1, 2, 3, 4, 5,
```

The launcher checked both GGUF shards by SHA-256 before each run. Both
logs reported 42/42 layers offloaded, with 10,645.26 MiB of model buffers on
CUDA0 and 11,012.53 MiB on CUDA1. Both guests exited with status 0 and
unloaded cleanly. Host VFIO bindings did not change.

| Guest | Run ID | Generated IDs |
| --- | --- | ---: |
| [T] NVIDIA 580.196.07 | `d4940a66461b49a78116780743cc58cf` | 64 |
| nvdriver `ea91b9d7` | `c97508a11568407387626e6567cc7f41` | 64 |

The two recorded arrays matched at all 64 positions. Their SHA-256
(compact JSON, no whitespace) was
`a832a79ed28d7dffc1b5c47be89fe7f40411110fc24b6c75c62a84d664a63351`.
This check did not compare logits or measure throughput.
