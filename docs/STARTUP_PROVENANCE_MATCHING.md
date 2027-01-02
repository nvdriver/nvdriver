# Matching reviewed startup observations

This read-only gate composes the existing #1065 qualification matrix with #1140
raw startup observations. It does not authorize runtime activation. Use a
reviewer-pinned digest of a reviewed JSON record, not a record synthesized
from the fresh capture being checked.

Schema 1 review record: `matrix` is the existing relative path/SHA256
qualification matrix reference; `reference` is an envelope from the
reviewed first-open session. A separate fresh capture envelope has
`schema: 1`. Both envelopes contain `log` (relative path and SHA256 of the
raw kernel log), sanitized `host_id`, `kernel`, `firmware` (same
caller-attested firmware identity as matrix), `candidate_commit`,
`module_sha256`, `bdf`, exact integer `attempt` and `generation`, and
`lifetime` (capture-owner unique module-lifetime ID). The capture owner must
actually link each log to the corresponding loaded module and session.
A hash or a caller assertion does not independently authenticate that link.

Run:

```sh
python3 tools/match_startup_provenance.py --artifact-dir captures \
  --review reviewed.json --review-sha256 REVIEWER_PIN \
  --current current.json --current-sha256 CAPTURE_ENVELOPE_DIGEST
```

The matrix must pass its existing two-architecture and raw artifact gates.
The reference must match the first-open chip/revision, host, BDF, kernel,
firmware identity and module digest. The fresh capture must have the same
exact source/module identity and all observed facts/container hashes.
The fresh attempt/generation are returned rather than copying the previous
session's token. A distinct lifetime and log are required (a conservative
anti-replay consistency check, not proof of freshness). Differences, even
in potentially variable heap or BAR facts, require explicit review.

A successful result is an observation match with activation_allowed=false.
It intentionally cannot generate a qualified DeviceScope: full ABI, auxiliary
firmware, actual board limits, topology and independently verified physical
evidence are not yet represented. Do not wire this result to a Physical
capability flag. No live GPU operations are performed.

See [startup capture](STARTUP_PROVENANCE.md) and [qualification matrix](COMPOSABLE_HARDWARE_QUALIFICATION.md) for the preceding evidence requirements.

Version 2 matches the capture format, exact required auxiliary role mask and all auxiliary input sources, sizes and SHA-256 digests. A V1-to-V2 or V2-to-V1 comparison requires a new reviewed capture. Matching V1 remains limited to its original observations, never authorizes activation, and does not establish auxiliary compatibility.

Version 3 additionally requires exact equality of the compiled RM catalog digest and all initialized runlist, policy and telemetry observations, including the presence or absence of a power-limit observation. This is conservative evidence consistency, not a complete ABI/topology/board safety qualification. A changed observed limit requires a new reviewed record.

Version 4 also compares the selected FWSEC input regions, applicable generic Falcon loader, descriptor selection and observed framebuffer carveout geometry through the existing exact auxiliary and extended-field equality checks. No match authorizes activation; missing required observations remain incomplete.

## Schema 2 reviewed board references

Schema 1 remains observation-only and reports board_reference_checked=false.
For the additional stock-board check, set the review record schema to 2
and include board_reference: {"host_id": "...", "report": {"path": "...",
"sha256": "..."}}. The capture envelope remains schema 1. The caller must
attest that the separately acquired [stock reference](BOARD_REFERENCE.md)
belongs to the same reviewed host and board. Both old and fresh candidate
observations must match the stock PCI identity, thermal thresholds and
have an active power cap inside the reported range. An unavailable
candidate observation fails schema 2. The check remains limited to reported
facts and never authorizes activation. VBIOS equivalence and independent
host attestation are not established.

Version 5 additionally matches the separately derived pre-start fingerprint (including the actual selected startup policy) and requires observed completion of both captures. It cannot authorize early startup from later observations or confer independent qualification.

## Signed pre-start comparison

The optional pre-start-only verifier requires a completed format-5 prior
capture, schema-2 board reference, passing qualification matrix and detached
Ed25519 signature over the exact reviewed JSON bytes. The reviewer public
key must be a canonical 44-byte DER SubjectPublicKeyInfo; its SHA-256 pin
must be obtained independently from the reviewer, not from the evidence
bundle. Signature is the raw 64-byte Ed25519 signature. Signed matching
requires OpenSSL 3.0+ for `pkeyutl -rawin`. The verifier needs only the public key.

```sh
python3 tools/match_startup_provenance.py --artifact-dir captures \
  --review reviewed.json --review-sha256 REVIEWER_PIN \
  --current current.json --current-sha256 CAPTURE_ENVELOPE_DIGEST \
  --prestart --reviewer-key reviewer.der --reviewer-key-sha256 TRUSTED_PIN \
  --signature review.sig --signature-sha256 SIGNATURE_DIGEST
```

The current input must be a format-5 prefix ending at the pre-start
boundary, before post-start observations. Its pre-start fingerprint must
match the completed reviewed reference. The reviewed board reference is
checked against the prior completed capture only. Fresh board/telemetry
and startup completion are not verified by this comparison.

A result contains prestart_match=true, review_signature_verified=true,
poststart_verified=false, observation_match=false and activation_allowed=false.
This is an offline reviewer-authenticity and observation-consistency
check, not live kernel attestation, an authenticated device lease,
evidence of physical execution or a production activation gate.
The capture owner still must establish actual hardware provenance.
Do not generate a signing key on behalf of a real reviewer or treat
a synthetic test signature as a physical qualification.

Qualification matrix schema 2 requires content-pinned build receipts for every architecture. The matcher revalidates them through the existing qualification gate and reports all_build_receipts_checked. Legacy matrix schema 1 reports false; neither mode independently proves source linkage or authorizes activation. The matrix schema is independent of the review/capture envelope schema.

For both full and signed pre-start comparisons, the current envelope must
select the last begin record for its BDF in the supplied log. An incomplete
later attempt still supersedes an earlier successful one. Other BDFs remain
independent; the reviewed historical reference may select its exact pinned
attempt. This is consistency within the supplied log, not proof that the log
is complete or that no newer device activity occurred outside it.
