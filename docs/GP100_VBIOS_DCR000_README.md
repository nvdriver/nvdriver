# GP100 P100 VBIOS offline serializer comparison

This package lets you compare VBIOS-derived GP100 PMGR/THERM records against
your own locally stored stock members. It runs entirely on your machine. It
does not access a GPU, BAR, PMU, I2C, a kernel module, firmware or the network,
and it never uploads or embeds your payloads.

It is intended for the upstream #488 discussion as **offline structural
evidence only**. A matching member is not a physical qualification and does
not prove thermal or power protection.

The current source reports version 2.0.1. It corrects the PMGR `0x28` header
count from a fixed eight to the highest active device index plus one (12 in
the three reference ROMs). The earlier published 2.0.0 archive is unchanged;
its hashes and output are not the corrected source's hashes and output.

## What is supported

- P100 VBIOS versions `86.00.3A.00.03`, `86.00.41.00.06` and
  `86.00.4D.00.01`.
- PMGR unit `0x18`: records `#5` (`0x2a`), `#6` (`0x26`), `#7` (`0x27`),
  `#8` (`0x28`) and optional `#9` (`0x29`). `#6` accepts equation types
  3/5/6/7 and keeps type 0 disabled. Type 3 is retained as a header-only
  placeholder: the original type-3 row has host fields whose serializer is
  unresolved, so those fields are not emitted. That row is incomplete and no
  original-equivalence claim is made for it.
- THERM unit `0x14`: classes `0x22` and `0x23`.
- THERM class `0x24` is refused: there is no VBIOS-derived table or GP100
  field mapping for it.

The package contains a PNY `86.00.4D.00.01` reference fingerprint and a Dell
`86.00.41.00.06` reference fingerprint. Your own dump may differ. If its
SHA256 is not a reference fingerprint, `identify` reports
`reference_image: false`; add `--accept-unverified-image` to process its
structure. That is version+structure-only and is never reported as a validated
reference image.

## Requirements

Python 3.10 or newer. The package uses the standard library only. No GPU,
driver, network, virtual environment or repository checkout is required.

## Quick start

Unzip the archive and run from the extracted directory:

```bash
python tools/gp100_vbios_offline_package.py identify --vbios /path/to/your.rom
python tools/gp100_vbios_offline_package.py selftest
```

Build the records that your local members will be compared with:

```bash
python tools/gp100_vbios_offline_package.py build \
  --vbios /path/to/your.rom --out ./build --policy
```

If your image is not an exact reference fingerprint:

```bash
python tools/gp100_vbios_offline_package.py build \
  --vbios /path/to/your.rom --out ./build --policy \
  --accept-unverified-image
```

`build` writes `pmgr-*.bin`, `therm-*.bin` and `report.json`. It refuses
unknown versions, missing tables, malformed tables and truncated inputs.

To replace a previous build, `--force` requires its intact `report.json` and
matching artifacts. It refuses an unidentified member directory. Concurrent
builds targeting the same output are refused; if a process is terminated,
remove a leftover `.gp100-build-<digest>.lock` sibling directory only after
confirming that no build is still using that output.

## Member input mapping

Create a directory containing your local stock members with these canonical
names:

```
pmgr-2a.bin   #5  PMGR I2C devices
pmgr-26.bin   #6  PMGR power equations
pmgr-27.bin   #7  PMGR power sensors
pmgr-28.bin   #8  PMGR power devices
pmgr-29.bin   #9  PMGR policy (optional, only with --policy)
therm-22.bin  #25 THERM devices
therm-23.bin  #26 THERM channels
```

Each PMGR file must be the exact group payload, starting at its E32 header
(`01 ff <class> 00`) and ending at the documented group length. THERM files
use their own headers: `01 01 22 00` for devices and `02 01 23 00` for
channels. Do not include a replay header, a transport frame or a surface
prefix. The expected lengths are in `report.json` and in the comparison
output.

If your files have different names, or live inside one local container, add a
manifest:

```json
{
  "schema": "gp100-stock-member-map/v1",
  "members": {
    "pmgr-2a.bin": {"file": "my-i2c-member.bin"},
    "pmgr-28.bin": {"file": "my-stock-surface.bin", "offset": "0x203b0", "length": 12864},
    "therm-22.bin": {"file": "my-therm-surface.bin", "offset": "0x3c4b0", "length": 1040}
  }
}
```

`offset` is a byte offset into your local file. `length` must be the number of
bytes to extract. No container format is assumed; the package reads exactly
those bytes. Always give both `offset` and `length`. Members omitted from a
manifest are reported as missing. Unknown canonical names are refused.

## Run the comparison

```bash
python tools/gp100_vbios_offline_package.py compare \
  --vbios /path/to/your.rom \
  --members /path/to/your/members \
  --policy \
  --report ./comparison.json
```

Add `--members-manifest ./members.json` when using a mapping manifest. Add
`--accept-unverified-image` only if `identify` says your image is not a
reference fingerprint.

Exit status:

- `0`: every selected record is present and byte-for-byte identical. With
  `--policy`, `pmgr-29.bin` is selected and therefore required for status 0.
- `1`: the comparison completed, but at least one member is different, missing
  or has the wrong length.
- `2`: invalid command input, unsupported version, a bad/unreadable manifest,
  an unreadable or invalid member path, or another refused input.

`input.file` in a report is an informational display label. The VBIOS SHA256
binds the ROM content, so a renamed file with identical bytes is accepted.

The comparison prints and writes:

- per-record `identical`, `different`, `missing` or `length_mismatch`;
- exact inclusive byte ranges for every differing byte;
- separated counts for documented PMGR #8 runtime ranges and for unexplained
  differences;
- SHA256 and length for every supplied member (no member bytes by default);
- a `summary` with `all_exact_match` and a plain `claim`.

`exact_match` is true only when every byte matches. PMGR #8 runtime ranges are
labelled but are **not** removed from the differing-byte count. A record with
differences only in runtime ranges is reported as `runtime_unknown_only` but
still `exact_match: false`. This avoids claiming a full match that the data
does not support.

`--report` refuses a path that aliases your VBIOS, member manifest or any
member/container file, including normalised, symlink and hard-link aliases
where supported. It checks before writing, so a rejected path leaves every
input unchanged.

The report contains offsets, lengths, hashes and statuses, not payload bytes.
Use `--include-bytes` only for local debugging if you also want the first
differing built/stock byte values.

## What to send back

Please send only the generated `comparison.json`, or the human-readable summary,
not the member files. A compact summary can be produced with:

```bash
python tools/gp100_vbios_offline_package.py compare \
  --vbios /path/to/your.rom \
  --members /path/to/your/members \
  --policy \
  --report ./comparison.json
```

The file contains:

- the VBIOS version and SHA256;
- whether it matched a reference fingerprint;
- per-record `status`, byte counts, ranges and member hashes;
- `summary.all_exact_match` and `summary.claim`.

It does not contain the stock payload bytes unless you explicitly pass
`--include-bytes`. Paths inside the report are file basenames, not absolute
paths.

If you prefer a one-line result, the minimum useful reply is:

```text
version=<version> reference_image=<true|false>
identical=<n> different=<n> missing=<n> length_mismatch=<n>
all_exact_match=<true|false>
differing=<artifact>:<ranges>
```

## Interpretation limits

- Identical means the package's VBIOS-derived bytes equal the supplied member
  bytes exactly. It does not prove that the member is stock-equivalent for
  records you did not supply.
- A difference may be a real board/firmware difference, a runtime field, a
  wrong member boundary or a different extraction offset. The ranges and the
  runtime labels help distinguish these; they do not guess.
- `86.00.4D.00.01` support uses an available PNY image as a fingerprint, not
  your board's image. Your local comparison is the authoritative check for
  your image.
- No result here establishes physical operation, thermal protection, power
  protection, clock/voltage behaviour or a successful #488 cold-POST.

## Files and provenance

The distribution includes the package tool, both serializer modules it
imports, the package tests, this README, the full technical notes, the MIT
license and `THIRD_PARTY.md`. `DIST-MANIFEST.json`, `PROVENANCE.md` and
`SHA256SUMS` record exact source commit, file hashes and the excluded-data
policy. No ROM, private replay image, credential or private repository locator
is included.

## Test the package itself

```bash
python -m unittest discover -s tests/offline -p 'test_gp100_vbios_offline_package.py' -v
python tools/gp100_vbios_offline_package.py selftest
```

The synthetic tests need no firmware. Reference-image tests skip unless these
variables point at local dumps:

```text
NV_RS_GP100_410006_VBIOS
NV_RS_GP100_3A0003_VBIOS
NV_RS_GP100_4D0001_VBIOS
```
