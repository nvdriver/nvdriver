# GP100 VBIOS offline validation and local-member comparison

Standalone, GPU-free and network-free validation of the reviewed GP100 P100
VBIOS-derived serializers for:

- `86.00.3A.00.03`
- `86.00.41.00.06`
- `86.00.4D.00.01`

The package reuses `tools/gp100_pmgr_payloads.py` (PMGR unit `0x18`, records
#5-#9) and `tools/gp100_therm_payloads.py` (THERM unit `0x14`, classes
`0x22`/`0x23`; class `0x24` refused). It adds a strict input gate,
deterministic report verification, a local stock-member comparison and a
prebuilt standalone distribution.

This is offline serializer evidence only. It is **not** a physical
qualification and does **not** demonstrate thermal or power protection.

## Source follow-up 2.0.1

This source revision corrects the PMGR `0x28` E32 header count: it is the
highest active device index plus one, or zero for an empty group. It is not a
fixed eight. Original 580.178.04 insertion and header-serialization functions
(`_nv018065rm` and `_nv017941rm`) establish this rule; bounded execution of
the original header serializer with synthetic groups confirmed the boundary
cases. The three reference ROMs have mask `0x00000cff`, requiring count 12.
Only this count changes their PMGR `0x28` payload; its corrected hash appears
below. This is static/emulated algorithm evidence, not a stock PMU capture.

The previously published 2.0.0 archive and tag remain unchanged. Reproducible
2.0.0 output did not establish stock equivalence. This document and the hashes
below describe the corrected source, not a replacement of that archive.

## Relation to upstream issue #488

Upstream issue #488 (https://github.com/nvdriver/nvdriver/issues/488) tracks
Pascal runtime bring-up on a GPU the firmware did not POST, including the
missing Pascal cold-POST/devinit path. This package is an offline precursor: it
reconstructs VBIOS-derived PMGR/THERM records and lets a board owner compare
them with locally stored stock members. It implements no devinit, PMU launch,
firmware change or cold-POST behaviour, and it makes no claim about #488
runtime behaviour.

## Files

```
tools/gp100_vbios_offline_package.py
tools/gp100_pmgr_payloads.py          (reused serializer)
tools/gp100_therm_payloads.py         (reused serializer)
tests/offline/test_gp100_vbios_offline_package.py
tests/offline/test_gp100_pmgr_payloads.py
tests/offline/test_gp100_therm_payloads.py
docs/GP100_VBIOS_OFFLINE_VALIDATION_PACKAGE.md
docs/GP100_VBIOS_DCR000_README.md
LICENSE
```

No ROM, captured PMU replay image, credential or per-card replay payload is
stored in these files. Real-dump tests read caller-supplied environment
variables and never copy the dumps into the tree.

## Quick start

Classify an input without writing:

```bash
python tools/gp100_vbios_offline_package.py identify --vbios /path/to/p100.rom
```

Build the six default records (PMGR #5-#8 + THERM `0x22`/`0x23`) and
`report.json`:

```bash
python tools/gp100_vbios_offline_package.py build \
  --vbios /path/to/p100.rom --out /tmp/gp100-package
```

Add the optional PMGR #9 policy record:

```bash
python tools/gp100_vbios_offline_package.py build \
  --vbios /path/to/p100.rom --out /tmp/gp100-package-policy --policy
```

An existing nonempty output requires `--force` and a prior package report
whose artifact selection, lengths and hashes match every existing artifact.
Member files without that report are refused. Policy-to-default replacement
uses the prior report to identify the optional artifact to remove. This is a
local integrity/ownership check, not an authenticated signature.

Cooperating builds targeting the same canonical output directory are refused
while another build holds its sibling `.gp100-build-<digest>.lock` directory.
The lock covers preflight, replacement and rollback. A terminated process can
leave a stale lock: remove that lock manually only after confirming that no
build using the output directory remains active. The tool never steals it.

Recompute and compare an existing output directory, including its report
claims, record hashes, provenance, limitations and deterministic layout:

```bash
python tools/gp100_vbios_offline_package.py verify \
  --vbios /path/to/p100.rom --out /tmp/gp100-package-policy
```

Compare with local stock members (never uploaded):

```bash
python tools/gp100_vbios_offline_package.py compare \
  --vbios /path/to/p100.rom \
  --members /path/to/members \
  --policy \
  --report /tmp/comparison.json
```

Run the synthetic no-hardware self-check:

```bash
python tools/gp100_vbios_offline_package.py selftest
```

Exit status is `0` on success, `1` when a comparison completed but is not an
exact match, and `2` on refused/invalid input.

## Input policy

`build`/`compare` succeed only when all of these hold:

1. Exactly one `Version 86.00.XX.XX.XX` token is present, followed by
   whitespace, NUL or end-of-file; suffix characters are refused.
2. The version is one of the three supported versions.
3. The image SHA256 is one of the validated reference dumps, unless
   `--accept-unverified-image` is passed explicitly.
4. The required BIT `'P'` tables exist and have valid headers, strides and
   bounds.
5. The existing serializers accept every table.

Unknown versions are refused even with `--accept-unverified-image`. A
recognized version with a non-reference SHA256 is refused by default; the
explicit opt-in produces `support.status = "version-only-unverified-image"`.
Malformed, truncated, empty, oversized or ambiguous inputs are refused.

The optional PMGR #9 build additionally requires BIT `'P'` slots `0x2c`, `0x4c`
and `0x44`. THERM class `0x24` is always refused rather than guessed.

## Supported reference images

| Version | Size | SHA256 | Device | Source label | Layout anchors |
|---|---:|---|---|---|---|
| `86.00.3A.00.03` | 268800 | `02b5b273a601ca70964096c82d6db1da80a9920e3f4ef3fc6da8c8fee86e92e1` | `10de:15f8`, subsys `00000203` | Owner P100 PCIe 16GB backup, two identical reads | BIT `0xbe0`, P `0xcee`, DCB I2C `0x60fa` |
| `86.00.41.00.06` | 226470 | `8127957e0c025c740a089f15cc9deb8e7652dcf8cbc40f540564b6d6681948f0` | `10de:15f8`, subsys `00000203` | Dell P100 PCIe 16GB extracted VBIOS | BIT `0xbe0`, P `0xcee`, DCB I2C `0x60fa` |
| `86.00.4D.00.01` | 276992 | `fe338ee4dd647c81e1be1a26f03348c92364bb5d16ce3ca6bf6fd7c67602cfdc` | `10de:15f8`, subsys `00000203` | PNY P100 PCIe 16GB available reference | BIT `0xbb0`, P `0xcbe`, DCB I2C `0x6078` |

The `86.00.4D.00.01` fingerprint is an available PNY image, not proof that
dcr000's own dump is byte-identical. A local dump with the same version but a
different SHA256 is processed only with `--accept-unverified-image` and is
reported as version+structure-only.

The two original dumps are not byte-identical ROMs and their BIT table
absolute offsets differ, but the serializer outputs are byte-identical for the
supported records. The available `86.00.4D.00.01` image also produces the same
supported records.

### Reference record hashes

These are reproduction anchors produced by the reused serializers, not
comparisons against a captured stock payload.

| Artifact | Unit | Class | Length | SHA256 |
|---|---:|---:|---:|---|
| `pmgr-2a.bin` | `0x18` | `0x2a` | 528 | `59988e309bfb6de833c516668d07a22bf6799a0f6e6de4b5bb5430b0593672a1` |
| `pmgr-26.bin` | `0x18` | `0x26` | 1552 | `075896dd0662d3c9b564aafa83288617cb6a7bc7a4ff65e8d4e3609ecc9ad932` |
| `pmgr-27.bin` | `0x18` | `0x27` | 32288 | `ba8feab9fbaa0288f713645d8e174bab77069f7bfb1dc6fcd3cbda92ecd3d1de` |
| `pmgr-28.bin` | `0x18` | `0x28` | 12864 | `4e75f657d3542994b67c598c0538206f4be60d4f27207059e5063dde308efa5d` |
| `pmgr-29.bin` (optional) | `0x18` | `0x29` | 18112 | `9eac4879d832abb9712c1d4b834ff1302313c80a5e9fc84ab5f0b24796de75a7` |
| `therm-22.bin` | `0x14` | `0x22` | 1040 | `eea4038ecc41bae791196d50718710ea50e208033f6875f68f5730185cd2dcff` |
| `therm-23.bin` | `0x14` | `0x23` | 12288 | `210b164c70da65b2e25b0e77bab490a652741697853368750ab2d490a2288741` |
| `therm-24.bin` | `0x14` | `0x24` | 0x1250 | refused, not written |

## Local stock-member comparison

`compare` accepts an explicit member directory. Default canonical names are the
same artifacts written by `build`:

```
pmgr-2a.bin, pmgr-26.bin, pmgr-27.bin, pmgr-28.bin,
pmgr-29.bin (optional), therm-22.bin, therm-23.bin
```

Each PMGR file is the exact group payload, starting at its E32 header
(`01 ff <class> 00`) and ending at the documented length. THERM files use
`01 01 22 00` for devices and `02 01 23 00` for channels. A replay header,
transport frame or surface prefix must not be included.

An optional manifest maps different local names, or extracts a group from one
local container by explicit offset and length:

```json
{
  "schema": "gp100-stock-member-map/v1",
  "members": {
    "pmgr-2a.bin": {"file": "my-i2c.bin"},
    "pmgr-28.bin": {"file": "stock.bin", "offset": "0x203b0", "length": 12864}
  }
}
```

No container format is assumed; the package reads exactly those bytes. Unknown
canonical names are refused. Unlisted expected members are reported as missing.

The comparison reports `identical`, `different`, `missing` or
`length_mismatch`, exact inclusive byte ranges, SHA256 and length for each
member, and a summary. Missing and wrong-length members are never partially
matched.

PMGR #8 runtime ranges (`0x0c-0x0f`, `0x12-0x13`, `0x14-0x17`) are labelled
separately. They are **not** subtracted from the differing-byte count:
`exact_match` is true only when every byte is equal. A difference only in
those ranges is reported as `runtime_unknown_only` but remains not exact.
Member bytes are omitted by default; `--include-bytes` is an explicit local
debugging option.

`--report` is checked before any write. It refuses a path that aliases the
VBIOS input, the member manifest, or any mapped member/container file,
including direct, normalised, symlink and hard-link aliases where the platform
supports them. The input bytes are left unchanged on refusal.

## Verify behaviour

`verify` rebuilds the records and compares the deterministic report fields with
the stored `report.json` by JSON path. The VBIOS SHA256 binds the ROM content;
`input.file` is an informational display label, so a renamed file with the same
bytes is accepted. `verify` rejects changed record hashes, changed provenance,
removed limitations, altered `stock_equivalent`/`submission_ready` claims,
unknown keys, invalid option types and old report schemas. It also checks the
VBIOS hash, artifact hashes, missing/extra files, and the expected record
lengths.

## Proven fields

| Record | Derived from the VBIOS |
|---|---|
| PMGR #5 (`0x2a`) | DCB I2C device type and address, derived index/count/mask, E32 header |
| PMGR #6 (`0x26`) | BIT `'P'` `0x40` entry type and type-dependent bytes for types 3/5/6/7; type 3 is a retained header-only placeholder (type selector only). The original type-3 host fields have no verified wire mapping, so that row is incomplete and not original-equivalent; BIT `'P'` `0x6c` device-0 maximum voltage |
| PMGR #7 (`0x27`) | BIT `'P'` `0x28` sensor type and VBIOS bytes; DCB I2C device type for type 1; derived count/mask. Types 1/2 serialize; type 0 stays disabled and other nonzero types are refused before setting a presence bit. |
| PMGR #8 (`0x28`) | BIT `'P'` `0x3c` bytes 1/6/10/14/15; derived count/mask, type-2 input indices and weights |
| PMGR #9 (`0x29`, optional) | BIT `'P'` `0x2c` policy rows, `0x4c` relationships, `0x44` empty table; derived masks |
| THERM `0x22` | BIT `'P'` `0x14` device row type and device count |
| THERM `0x23` | BIT `'P'` `0x48` presence mask, device-channel type, byte 1, provider and 4-bit sensor index. Only device-channel type 1 is serialized; type-2 channel field mapping is unresolved and refused. |

## Unknown runtime fields

| Record | Field | Status |
|---|---|---|
| PMGR #8 | `+0x0c`, `+0x12`, `+0x14` | Runtime Pmgr fields (`+0xdd9..+0xe04`). No P100 writer or capture; the builder emits unverified V100 reference values `2/100/1`, not proven P100 defaults. |
| PMGR #7 | `+0x10`; `0x1000`; `0xa00007ef`; type-2 bytes | `108000` kHz is the V100 clock-domain-`0x17` reference; the format/ABI constants remain unresolved. |
| PMGR #5 | `+0x8 = 0xc28` | Constant also occurs in unrelated RM code; PMGR consumer/source unresolved. |
| PMGR #6 | type-1 mapping | Not established; the reference images contain equation types 5/5/3. Type 3 keeps only the earlier header-only placeholder output (type selector only); the original type-3 host fields have no verified wire mapping, so that row is incomplete and carries no original-equivalence claim. |
| PMGR #9 | policy values/relations | VBIOS structure is applied, but P100 runtime policy values were not captured. |
| THERM `0x22`/`0x23` | scale, clamp, apply, min/max, extended device rows | Runtime Therm HAL values; zero-filled and not stock-equivalent. |
| THERM `0x24` | entire class | No VBIOS table/header/field mapping; refused. |

## Missing reference data

1. No captured GP100 stock PMU super-surface is bundled or captured here, so
   the package itself does not compare any record with a real stock payload.
2. No capture of the P100 runtime Pmgr object fields consumed by #8; no
   initializer was found in 580.178.04.
3. No reference for THERM class `0x24`, THERM function-3 arming, or the
   function 6/`0x0a`/`0x04` control effects.
4. No evidence that these SET records establish autonomous thermal or power
   protection; PMU/PMGR coupling and PMU/fuse I2C ownership remain.
5. `86.00.3A.00.03` comes from two identical reads of one owner backup. The
   available `86.00.4D.00.01` is a PNY image, not dcr000's own dump.
6. A local stock-member comparison can show equality or offsets for the
   supplied members; it adds no runtime, thermal or power qualification.

## Prebuilt distribution

The published archive is prebuilt from the reviewed source selection; this
public source tree does not include a distribution builder. The archive
contains the package tool, both serializer dependencies, the package tests,
this note, the dcr000 README, `LICENSE`, `THIRD_PARTY.md`, `PROVENANCE.md`,
`DIST-MANIFEST.json` and `SHA256SUMS`. It contains no ROM, replay payload,
stock member bytes or credential, and no private repository locator:
provenance uses exact commits and file hashes only. The archive is tested by
extracting it outside the repository and running `selftest`, the unit suite and
a build/verify/compare round-trip.

## Reproducible tests

Synthetic tests need no ROM and no network:

```bash
python -m unittest discover -s tests/offline -p 'test_gp100_vbios_offline_package.py' -v
```

Reference tests are opt-in and read only caller-supplied paths:

```text
NV_RS_GP100_3A0003_VBIOS
NV_RS_GP100_410006_VBIOS
NV_RS_GP100_4D0001_VBIOS
```

They assert the input SHA256, version, `support.status = reference-image` and
every reference record hash. Without the variables, the reference tests skip.

Test counts are revision- and platform-specific. Run the three suites below
and retain their complete totals, including skips; optional local ROMs and
platform capabilities affect which tests execute. The earlier released
archive's counts do not describe this corrected source revision.

```bash
python -m unittest discover -s tests/offline -p 'test_gp100_pmgr_payloads.py'
python -m unittest discover -s tests/offline -p 'test_gp100_therm_payloads.py'
python -m unittest discover -s tests/offline -p 'test_gp100_vbios_offline_package.py'
```

The suite covers: build/verify, report tamper rejection, report/input path
aliases and nonregular destinations, 4D/41/3A reference builds, cross-version
identical records, comparison identity, changed-byte offsets, runtime-unknown
labelling, missing members, truncated members, manifest aliases, offsets and
nonregular files, deeply nested JSON, unknown manifest names, negative/oversized
surface bounds, force-output preflight including policy-to-default cleanup,
transactional replacement with backup recovery on failure or cancellation,
build/input and stale-artifact alias protection, mapped-container bounds,
sensor-type and DCB/voltage/policy/THERM header refusals, THERM type-2 channel
refusal, version-token and duplicate-marker checks, malformed JSON/UTF-8
handling and standalone `selftest`.

Additional regressions cover runtime-only differences remaining non-exact,
sparse E32 masks through bit 31, absent zero table pointers, hardlinked output
destinations, stale whole-file size observations, integer-limit JSON errors,
prior-package integrity and overlapping build refusal. A whole-file member
mapping compares the opened file through EOF; an explicit offset/length
mapping compares only that declared bounded range.

## Limitations and non-claims

- Offline software only: no GPU, BAR, PMU, I2C, kernel module, firmware,
  capture, reset, tracing or network access.
- Record hashes prove reproducible tool output, not stock equivalence.
- All records remain `stock_equivalent = false` and `submission_ready = false`;
  runtime fields are zero/reference values and class `0x24` is absent.
- The version allowlist is exact. A structurally similar VBIOS is refused
  unless its version is supported; a supported version still needs
  `--accept-unverified-image` when its SHA256 is not a reference dump.
- Offline serializer checks and local member comparisons do not prove physical
  operation, thermal protection or power protection.
- This package is not a physical qualification, not a PMU payload ready to
  send, and not a cold-POST/devinit implementation for issue #488.
