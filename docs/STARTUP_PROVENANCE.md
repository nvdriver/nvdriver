# Opt-in startup provenance capture (epic #1034)

This diagnostic is default-off. It does not change the admission, fallback,
DMA ownership, firmware validation or startup policy. On an authorized
isolated test GPU, enable the read-only module parameter
`firmware_provenance=1` when loading the test module using the existing
bring-up procedure. Do not rebind a working display GPU for this test.

Version 5 of the existing split-RM loader associates observations with a module-lifetime
attempt ID and the existing suspend/DMA generation. After a main GSP-RM
container or the GMC auxiliary ucodes container has staged successfully,
and before its original firmware handle is released, the kernel hashes the
loader-owned container using the driver's own SHA-256, which needs no kernel
crypto support. A digest that cannot be computed (for the compiled catalog, a
failed allocation) emits a digest_error record; it does not change the loader
result. The observed SHA-256 identifies the original
container bytes, not transformed DMA data or all firmware inputs. This is
not an attestation of signature validation or successful firmware execution.

After GSP boot and static-info/PCI discovery, the driver logs its already
read chip/product/subsystem, revision and interface-mode facts, all three
engine capability words, memory/heap and BAR sizes, and available PMA/VA
facts. It performs no additional MMIO reads. Zero can mean unavailable for
some legacy facts (e.g. PMA total). These observations are not a complete
topology, board-limit or ABI digest. They omit fuses/runlist details, actual power and thermal limits and other sources
that need separate evidence and review. No hardware manifest is activated
from these records.

Retain the raw kernel log for a single module lifetime, including the begin
records. Run:

```sh
python3 tools/parse_startup_provenance.py captured-kernel.log > observations.json
```

The parser correlates device BDF and attempt, validates required staged roles
and fact fields, preserves digest failures and missing data, and refuses
duplicates/ambiguous or malformed records with the identifiable nvidia_rs provenance version marker. Lines lacking that marker cannot be identified as provenance; a truncated or omitted log is not proof of completeness. The input hash identifies the
capture; it does not authenticate it. A complete capture means only that
this diagnostic's defined observation set was collected. It does not imply
successful full startup, real hardware qualification, verified ABI/board
limits or authorization to switch to generated provider selection.

Attempt IDs come from a module-wide atomic counter. In all versions, the
parser rejects reuse of an ID even on a different PCI device in one capture.
Interleaved observations with distinct IDs remain valid; numeric begin order
is not required. Keep separate module lifetimes in separate captures.

## Version 2 auxiliary observations

The attempt begins before the existing initialization step. The capture records
the already-prepared bootloader input (bundled image or external container),
external booter inputs before handle release, and the final bundled load/unload
pair after release fallback is settled. On non-FMC paths it also hashes the
existing VBIOS copy (the image chain read from the PROM, without padding), not a new ROM read.
An explicit required-role mask records the existing FMC/non-FMC path selection.
From V4 the parser checks this mask against the recorded chip family.
The parser requires role 0 (bootloader) for FMC and all four roles (bootloader,
load/unload booters, copied VBIOS) otherwise; missing hashes and inconsistent
roles are incomplete. Version 1 logs remain parseable but cannot supply these
additional observations. These are input fingerprints, not hashes of patched
DMA images, all FWSEC inputs, or an authenticated ABI/board-limit scope.

## Version 3 compiled RM catalog and initialized topology

The selected RM API method tables (including extra methods), class ancestry,
and resource descriptors are streamed in an explicitly framed, fixed-width
little-endian format into the driver's own SHA-256. No pointers, Rust padding,
or temporary full-catalog allocation enter the digest. This is a fingerprint
of the compiled catalog, not all RPC, UVM, firmware wire layouts or behavior.

After the existing startup sequence succeeds, the owner records all 64
observed runlist slots in eight groups with validity bits, its final copy
engine policy, display fuse interpretation, and already-discovered telemetry
channel/thermal limit observations. The power limit is emitted only when
an existing query returns a usable value; missing means unknown, and zero
thermal fields may mean unavailable. No new MMIO or firmware control calls
are introduced. The recorded topology is the existing bounded discovery
table, not proof that every physical engine was enumerated. Board telemetry
is partial and not an authoritative safety envelope.

V3 completeness requires the catalog digest and all runlist groups, policy
and telemetry records in addition to V2 inputs. V1/V2 remain parseable,
but the version must be matched exactly to reviewed records. No capture
format grants activation or substitutes for actual physical qualification.

The compiled interface digest now includes the existing UVM base and extended
route tables, per-file legacy overrides, the selected profile's UVM overlay
and removals, and explicit compiled queue, GSP argument, GMC, high-security
request, RM allocation, channel, RUSD and framing layout fields. The stream
begins with a new domain marker, so earlier catalog-only fingerprints cannot
match it. This remains a selected definition fingerprint; it does not claim
that all firmware fields, generated control handlers, or actual runtime
requests are covered.

## Version 4 selected FWSEC inputs and carveout observations

Non-FMC capture records the two exact original VBIOS regions selected by
the parsed FWSEC descriptor: V2 code/data or V3 combined image/signature
table. Turing/GA100 also record the bundled generic Falcon loader code.
These are input fingerprints, not signature verification or a digest of
the patched image. An out-of-range diagnostic region simply leaves the
capture incomplete. The existing boot and security policy are unchanged.

The same capture records the parsed descriptor version/ROM offset and the
owner's existing FB, VGA, FRTS, WPR2 and heap layout values after boot.
These are observed/derived carveout geometry, not a complete board-limit
attestation. V4 non-FMC capture requires all those records and the
applicable auxiliary inputs; FMC retains the bootloader-only auxiliary set.
The exact matcher compares these additional fields and format as before.

The compiled-interface stream domain v2 includes a v3 GMC transport section
that fingerprints the host queue stride and record limit from msgq_gmc
alongside the selected
GMC profile major release, continuation-record function ID, plaintext/encrypted
RPC length bounds, large-record/stale-slot limits and the eleven compiled
GMCAPI command IDs. This is definition coverage, not evidence of actual
command availability or behavior. V1 stream digests cannot match the new
stream; older captures remain parseable and require their exact original digest.

## Version 5 pre-start and post-start evidence

V5 records the actual selected StartupPlan's versioned policy bits immediately
before the split-RM executor runs. Bit 0 selects MMU v3, bit 1 the copy class
database, bit 2 Turing BAR1 and bit 3 GMC telemetry suppression. A completion
marker follows successful required initialization and the existing best-effort
providers only when DeviceInfo returned full pages through a final page.
A missing reply or a fourth page with bMore leaves the capture incomplete.
The marker does not imply all optional facilities succeeded.

The parser distinguishes prestart_complete from capture_complete. The former
requires the initial observation set and boundary; the latter additionally
requires the post-start observations and completion marker. A prestart_sha256
covers the canonical initial facts, staged and auxiliary fingerprints, compiled
catalog, applicable security/carveout observations, BDF and selected policy.
It deliberately excludes the later runlist/power/thermal/policy reports and
session attempt/generation so separately recorded sessions can be compared.
The caller must still bind the log to its exact module lifetime and device
lease. This snapshot is collected after GSP boot, not before firmware boot.
It cannot be substituted for a full verified DeviceScope or independently
authenticated physical qualification, and grants no activation permission.

Selection policy encoding version 2 adds bit 4 for the upstream GA100 PCE-LCE mapping stage, which precedes class-database synchronization. Its use is restricted to exact GA100 and requires the class DB bit. Policy version 2 also requires the Turing BAR1 bit exactly on Turing. Old version-1 snapshots remain readable but cannot match version-2 selection fingerprints.
