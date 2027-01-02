#!/usr/bin/env python3
"""Parse opt-in nvdriver startup observations, never certify hardware support."""
import argparse
import hashlib
import json
from pathlib import Path
import re

PREFIX = re.compile(r"\bnvidia_rs\s+([0-9a-f]{4}:[0-9a-f]{2}:[0-9a-f]{2}\.[0-7]):\s+(?:ga10x: )?provenance v([12345]) (.+)$")
BEGIN = re.compile(r"begin attempt=([0-9]+) generation=([0-9]+)")
DIGEST = r"(?:sha256=([0-9a-fA-F]{64})|digest_error=(-[1-9][0-9]*))"
STAGED = re.compile(r"staged attempt=([0-9]+) role=([01]) version=([0-9]+\.[0-9]+\.[0-9]+) size=([0-9]+) " + DIGEST)
AUX = re.compile(r"auxiliary attempt=([0-9]+) role=([0-6]) source=([0-2]) size=([0-9]+) " + DIGEST)
AUX_SET = re.compile(r"auxiliary set \(attempt, required roles, reserved, reserved\) ([0-9a-f]{1,16}) ([0-9a-f]{1,16}) 0 0")
CATALOG = re.compile(r"catalog attempt=([0-9]+) " + DIGEST)
V3_FIELDS = {
    "policy (attempt, stubbed ce, class db, display fused off)": "policy",
    "telemetry (attempt, channels, slowdown c, shutdown c)": "telemetry",
    "power limit (attempt, policy, mw, reserved)": "power_limit",
    "runlists (attempt, first engine, valid mask, values)": "runlists",
}
V4_FIELDS = {
    "security (attempt, descriptor version, rom offset, generic loader)": "security",
    "carveout fb (attempt, fb size, vga addr, vga size)": "carveout_fb",
    "carveout frts (attempt, frts addr, frts size, reserved)": "carveout_frts",
    "carveout wpr (attempt, wpr addr, wpr size, reserved)": "carveout_wpr",
    "carveout heap (attempt, heap addr, heap size, reserved)": "carveout_heap",
}
PRESTART = re.compile(r"prestart \(attempt, policy version, selection bits, reserved\) ([0-9a-f]{1,16}) ([12]) ([0-9a-f]{1,16}) 0")
POSTSTART = re.compile(r"poststart \(attempt, reserved, reserved, reserved\) ([0-9a-f]{1,16}) 0 0 0")
FIELDS = {
    "identity (attempt, chip, product, subsystem)": "identity",
    "revisions (attempt, boot42 revisions, pci rev, gmc)": "revisions",
    "engine report (attempt, caps0, caps1, caps2)": "engine_report",
    "memory (attempt, fb bytes, heap base, heap limit)": "memory",
    "bars (attempt, bar0 bytes, bar1 bytes, bar2 bytes)": "bars",
    "limits (attempt, pma bytes, max user va, split vas)": "limits",
}

def bounded(value, maximum=(1 << 64) - 1):
    if not 0 <= value <= maximum:
        raise ValueError("numeric field out of range")
    return value

def parse(raw):
    """One module lifetime per input; a duplicate begin is ambiguous."""
    attempts = {}
    seen_attempt_ids = set()  # module-wide atomic counter
    versions = set()
    for lineno, line in enumerate(raw.splitlines(), 1):
        # Both the record and malformed-prefix patterns require this literal.
        if "provenance v" not in line:
            continue
        match = PREFIX.search(line)
        if not match:
            if re.search(r"\bnvidia_rs\b.*\bprovenance v[0-9]+\b", line):
                raise ValueError(f"line {lineno}: malformed provenance prefix or truncated record")
            continue
        bdf, version, record = match.groups()
        version = int(version)
        try:
            versions.add(version)
            if len(versions) != 1:
                raise ValueError("mixed provenance versions in one module lifetime")
            if m := BEGIN.fullmatch(record):
                attempt, generation = (bounded(int(x)) for x in m.groups())
                key = (bdf, attempt)
                if attempt == 0 or attempt in seen_attempt_ids:
                    raise ValueError("zero or duplicate attempt (separate module lifetimes)")
                seen_attempt_ids.add(attempt)
                attempts[key] = {"bdf": bdf, "attempt": attempt, "generation": generation,
                                 "firmware": {}, "facts": {}, "format": version, "auxiliary": {}}
                continue
            if m := STAGED.fullmatch(record):
                a, role, version, size, digest, error = m.groups()
                row = attempts[(bdf, bounded(int(a)))]
                if role in row["firmware"] or row["facts"] or "auxiliary_required" in row or (role == "1" and "0" not in row["firmware"]):
                    raise ValueError("duplicate or out-of-order staged observation")
                size = bounded(int(size))
                if not size:
                    raise ValueError("zero-sized firmware")
                entry = {"version": version, "size": size}
                if digest:
                    if digest == "0" * 64:
                        raise ValueError("zero digest")
                    entry["sha256"] = digest.lower()
                else:
                    entry["digest_error"] = int(error)
                row["firmware"][role] = entry
                continue
            if version >= 2:
                if m := AUX.fullmatch(record):
                    a, role, source, size, digest, error = m.groups()
                    row = attempts[(bdf, bounded(int(a)))]
                    if role in row["auxiliary"] or row["facts"] or "auxiliary_required" in row:
                        raise ValueError("duplicate or out-of-order auxiliary observation")
                    if version < 4 and int(role) > 3:
                        raise ValueError("auxiliary role not defined in this format")
                    if (role in ("3", "4", "5") and source != "2") or (role in ("0", "1", "2") and source == "2") or (role == "6" and source != "0"):
                        raise ValueError("invalid auxiliary source")
                    size = bounded(int(size))
                    if not size:
                        raise ValueError("zero-sized auxiliary input")
                    entry = {"source": int(source), "size": size}
                    if digest:
                        if digest == "0" * 64:
                            raise ValueError("zero digest")
                        entry["sha256"] = digest.lower()
                    else:
                        entry["digest_error"] = int(error)
                    row["auxiliary"][role] = entry
                    continue
                if m := AUX_SET.fullmatch(record):
                    a, required = (bounded(int(x, 16)) for x in m.groups())
                    row = attempts[(bdf, a)]
                    if required not in ((1, 63, 127) if version >= 4 else (1, 15)) or row["facts"] or "auxiliary_required" in row or "0" not in row["firmware"]:
                        raise ValueError("invalid or out-of-order auxiliary set")
                    row["auxiliary_required"] = required
                    continue
            if version >= 3 and (m := CATALOG.fullmatch(record)):
                a, digest, error = m.groups()
                row = attempts[(bdf, bounded(int(a)))]
                if "catalog" in row or row["facts"] or "auxiliary_required" not in row:
                    raise ValueError("duplicate or out-of-order catalog observation")
                if digest == "0" * 64:
                    raise ValueError("zero digest")
                row["catalog"] = {"sha256": digest.lower()} if digest else {"digest_error": int(error)}
                continue
            if version == 5 and (m := PRESTART.fullmatch(record)):
                a, policy_version, bits = (bounded(int(v,16)) for v in m.groups())
                row = attempts[(bdf,a)]
                if "prestart" in row or set(row["facts"]) != set(FIELDS.values()) or "catalog" not in row:
                    raise ValueError("duplicate or out-of-order prestart boundary")
                if (bits > (15 if policy_version == 1 else 31)
                        or bool(bits & 8) != bool(row["facts"]["revisions"][2])
                        or (policy_version == 2 and (
                            bool(bits & 4) != (row["facts"]["identity"][0] >> 4 == 0x16)
                            or bool(bits & 16) != (row["facts"]["identity"][0] == 0x170)
                            or (bits & 16 and not bits & 2)))):
                    raise ValueError("invalid prestart selection")
                row["prestart"] = {"policy_version": policy_version, "selection_bits": bits}
                continue
            if version == 5 and (m := POSTSTART.fullmatch(record)):
                row = attempts[(bdf,bounded(int(m.group(1),16)))]
                if "prestart" not in row or row.get("poststart_complete"):
                    raise ValueError("duplicate or out-of-order poststart boundary")
                row["poststart_complete"] = True
                continue
            if version >= 3:
                for label, name in (V3_FIELDS | (V4_FIELDS if version >= 4 else {})).items():
                    if record.startswith(label + " "):
                        values = record[len(label)+1:].split()
                        if len(values) != 4 or not all(re.fullmatch(r"[0-9a-f]{1,16}", v) for v in values):
                            raise ValueError("invalid extended fact tuple")
                        attempt, x, y, z = (bounded(int(v, 16)) for v in values)
                        row = attempts[(bdf, attempt)]
                        if set(row["facts"]) != set(FIELDS.values()) or "catalog" not in row:
                            raise ValueError("extended facts precede initial observation")
                        if version == 5:
                            pre = name in V4_FIELDS.values()
                            if row.get("poststart_complete") or pre == ("prestart" in row):
                                raise ValueError("observation outside its startup phase")
                        ext = row.setdefault("extended", {})
                        if name == "runlists":
                            if x not in range(0,64,8) or y > 255:
                                raise ValueError("invalid runlist group")
                            if any((z >> (8*i)) & 255 for i in range(8) if not (y & (1<<i))):
                                raise ValueError("invalid runlist value without valid bit")
                            groups = ext.setdefault("runlists", {})
                            if str(x) in groups:
                                raise ValueError("duplicate runlist group")
                            groups[str(x)] = [y,z]
                        else:
                            if name in ext:
                                raise ValueError("duplicate extended fact")
                            if name.startswith("carveout_"):
                                if name != "carveout_fb" and z != 0:
                                    raise ValueError("invalid carveout reserved value")
                            else:
                                bounded(x, 0xffffffff)
                                bounded(y, 0xffffffff)
                                bounded(z, 0xffffffff)
                            if name == "security" and (x not in (2, 3) or y == 0 or z > 1 or (z != (x == 2))):
                                raise ValueError("invalid FWSEC descriptor selection")
                            if name == "policy" and (y > 1 or z > 1):
                                raise ValueError("invalid policy flags")
                            if name == "power_limit" and (x > 255 or z != 0):
                                raise ValueError("invalid power limit fields")
                            ext[name] = [x,y,z]
                        break
                else:
                    name = None
                if name is not None:
                    continue
            for label, name in FIELDS.items():
                if record.startswith(label + " "):
                    values = record[len(label)+1:].split()
                    if len(values) != 4 or not all(re.fullmatch(r"[0-9a-f]{1,16}", v) for v in values):
                        raise ValueError("invalid fact tuple")
                    attempt, *facts = [bounded(int(v, 16)) for v in values]
                    row = attempts[(bdf, attempt)]
                    if version == 5 and "prestart" in row:
                        raise ValueError("initial fact after prestart boundary")
                    if name in row["facts"]:
                        raise ValueError("duplicate fact")
                    if name == "identity":
                        bounded(facts[0], 0x3ff)
                        bounded(facts[1], 0xffffffff)
                        bounded(facts[2], 0xffffffff)
                    elif name == "revisions":
                        bounded(facts[0], 0xfff)
                        bounded(facts[1], 0xff)
                        bounded(facts[2], 1)
                    elif name == "engine_report":
                        for v in facts:
                            bounded(v, 0xffffffff)
                    elif name == "limits":
                        bounded(facts[2], 1)
                    row["facts"][name] = facts
                    break
            else:
                raise ValueError("unrecognized provenance record")
        except (ValueError, KeyError) as exc:
            raise ValueError(f"line {lineno}: {exc}") from exc
    out = []
    for row in attempts.values():
        missing = sorted(set(FIELDS.values()) - set(row["facts"]))
        gmc = row["facts"].get("revisions", [0, 0, None])[2]
        roles = {"0", "1"} if gmc == 1 else {"0"}
        missing += ["firmware role " + r for r in sorted(roles - set(row["firmware"]))]
        missing += ["firmware role " + r + " digest" for r, x in row["firmware"].items() if "sha256" not in x]
        if gmc == 0 and "1" in row["firmware"]:
            missing.append("unexpected ucodes role for legacy path")
        if len({x["version"] for x in row["firmware"].values()}) > 1:
            missing.append("inconsistent firmware release versions")
        if row["format"] >= 2:
            required = row.get("auxiliary_required")
            if required is None:
                missing.append("auxiliary set")
            else:
                if row["format"] >= 4 and "identity" in row["facts"]:
                    chip = row["facts"]["identity"][0]
                    arch = chip >> 4
                    # Match GspFirmwareChipFamily::from_boot_id and boot_mode.
                    if arch == 0x16 or chip == 0x170:
                        mask = 127
                    elif arch in (0x17, 0x19):
                        mask = 63
                    elif arch in (0x18, 0x1a, 0x1b, 0x1c):
                        mask = 1
                    else:
                        mask = 0
                    if required != mask:
                        missing.append("auxiliary set disagrees with boot family")
                    required = mask
                expected = {str(i) for i in range(7 if row["format"] >= 4 else 4) if required & (1 << i)}
                actual = set(row["auxiliary"])
                missing += ["auxiliary role " + r for r in sorted(expected - actual)]
                missing += ["unexpected auxiliary role " + r for r in sorted(actual - expected)]
            missing += ["auxiliary role " + r + " digest" for r, x in row["auxiliary"].items() if "sha256" not in x]
        if row["format"] >= 4:
            ext = row.get("extended", {})
            new_fields = set(V4_FIELDS.values())
            if required == 1:
                if new_fields & ext.keys():
                    missing.append("unexpected non-FMC security/carveout observations")
            elif required in (63, 127):
                missing += sorted(new_fields - ext.keys())
                if "security" in ext and bool(ext["security"][2]) != (required == 127):
                    missing.append("generic loader role disagrees with descriptor selection")
        if row["format"] == 5:
            # Pre-start projection intentionally excludes all facts discovered
            # by the later providers. It is not a complete DeviceScope.
            pre_missing = list(missing)
            if "sha256" not in row.get("catalog", {}):
                pre_missing.append("RM catalog digest")
            if "prestart" not in row:
                pre_missing.append("prestart boundary")
            pre_ext = {k:v for k,v in row.get("extended", {}).items() if k in V4_FIELDS.values()}
            row["prestart_complete"] = not pre_missing
            row["prestart_missing"] = pre_missing
            if not pre_missing:
                payload = {"domain": "nvdriver-prestart-v5", "bdf":row["bdf"],
                           "facts":row["facts"], "firmware":row["firmware"],
                           "auxiliary":row["auxiliary"], "auxiliary_required":required,
                           "catalog":row["catalog"], "security_and_carveouts":pre_ext,
                           "selection":row["prestart"]}
                row["prestart_sha256"] = hashlib.sha256(json.dumps(payload,sort_keys=True,separators=(",",":")).encode()).hexdigest()
            missing = list(pre_missing)
            if not row.get("poststart_complete"):
                missing.append("poststart boundary")
        if row["format"] >= 3:
            if "sha256" not in row.get("catalog", {}):
                missing.append("RM catalog digest")
            ext = row.get("extended", {})
            for name in ("policy", "telemetry"):
                if name not in ext:
                    missing.append(name)
            for first in range(0, 64, 8):
                if str(first) not in ext.get("runlists", {}):
                    missing.append("runlist group " + str(first))
        if row["format"] == 5 and "prestart" in row and "policy" in row.get("extended", {}):
            if bool(row["prestart"]["selection_bits"] & 2) != bool(row["extended"]["policy"][1]):
                missing.append("copy policy differs from selected startup plan")
        row["capture_complete"] = not missing
        row["missing_or_inconsistent"] = list(dict.fromkeys(missing))
        row["scope"] = "partial observed facts and staged-container hashes; not qualified DeviceScope"
        out.append(row)
    return out

def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("log", type=Path, help="one module lifetime, including the begin records")
    a = p.parse_args()
    try:
        raw = a.log.read_bytes()
        rows = parse(raw.decode("utf-8", errors="strict"))
        print(json.dumps({"schema": 1, "input_sha256": hashlib.sha256(raw).hexdigest(),
                          "attempts": rows, "qualification": "not established"}, indent=2))
        return 0 if rows and all(r["capture_complete"] for r in rows) else 1
    except (OSError, UnicodeError, ValueError) as exc:
        p.error(str(exc))

if __name__ == "__main__":
    raise SystemExit(main())
