"""Read-only inspection of explicit staged module artifacts.

Plan dependency ordering from modinfo metadata. This does not run modprobe,
load modules, verify signatures, compare symbol CRCs or certify a transition.
External dependencies remain unresolved unless a future qualified adapter
provides evidence. Use only a controlled staging directory.
"""
import argparse
import json
from pathlib import Path
import re
import subprocess
from live_upgrade_artifacts import verify_manifest

NAME = re.compile(r"[A-Za-z0-9_][A-Za-z0-9_-]*\Z")
MODULE_FILE = re.compile(r"\.ko(?:\.(?:xz|zst|gz))?\Z")


def normalize(name):
    if not isinstance(name, str) or not NAME.fullmatch(name):
        raise ValueError("invalid module name")
    return name.replace("-", "_")


def modinfo(path):
    # Absolute filename, not a module name. No shell, no load, no scripts.
    result = subprocess.run(["modinfo", "-0", str(path.absolute())],
                            capture_output=True, check=True, timeout=15)
    return result.stdout


def parse_metadata(data):
    if not isinstance(data, bytes):
        raise ValueError("invalid modinfo output")
    fields = {}
    for raw in data.split(b"\0"):
        if not raw:
            continue
        # kmod -0 emits raw key=value records (and a filename: field).
        # Some implementations emit key: value instead. Split only at the
        # first separator so softdep/firmware values may contain colons.
        match = re.fullmatch(r"([A-Za-z0-9_]+)[:=](.*)",
                             raw.decode("utf-8", "strict"), re.DOTALL)
        if match is None:
            raise ValueError("invalid modinfo record")
        key, value = match.groups()
        fields.setdefault(key, []).append(value.strip())
    def one(key, required=False):
        values = fields.get(key, [])
        if len(values) > 1 or (required and (not values or not values[0])):
            raise ValueError("missing or ambiguous modinfo field: " + key)
        return values[0] if values else ""
    name = normalize(one("name", True))
    vermagic = one("vermagic", True)
    dependencies = one("depends")
    hard = sorted({normalize(n.strip()) for n in dependencies.split(",") if n.strip()})
    # Soft dependencies, aliases and firmware are requirements to investigate,
    # not an excuse to infer a complete dependency closure.
    return {"name": name, "vermagic": vermagic, "depends": hard,
            "softdep": fields.get("softdep", []),
            "firmware": sorted(set(fields.get("firmware", []))),
            "signer_present": bool(one("signer")),
            "sig_key_present": bool(one("sig_key")),
            "sig_hashalgo": one("sig_hashalgo") or None}


def plan_generation(root, manifest, kernel, *, inspect=modinfo):
    verify_manifest(root, manifest, kernel)
    root = Path(root)
    modules = {}
    for record in manifest["artifacts"]:
        if record["kind"] != "module":
            continue
        relative = record["path"]
        if not MODULE_FILE.search(relative):
            raise ValueError("module artifact does not have a module filename")
        item = parse_metadata(inspect(root / relative))
        if item["name"] in modules:
            raise ValueError("duplicate normalized module name: " + item["name"])
        item["path"] = relative
        modules[item["name"]] = item
    if not modules:
        raise ValueError("no staged kernel modules")
    # Recheck identity after metadata inspection. Not a substitute for a
    # protected staging directory or final activation-time verification.
    verify_manifest(root, manifest, kernel)
    order, pending = [], set(modules)
    while pending:
        ready = sorted(n for n in pending if not (set(modules[n]["depends"]) & pending))
        if not ready:
            raise ValueError("cyclic staged module dependencies")
        order.extend(ready)
        pending.difference_update(ready)
    external = sorted({d for item in modules.values() for d in item["depends"] if d not in modules})
    mismatches = sorted(n for n, item in modules.items() if item["vermagic"].split()[0] != kernel)
    soft = sorted(n for n, item in modules.items() if item["softdep"])
    unsigned = sorted(n for n, item in modules.items() if not item["signer_present"] or not item["sig_key_present"])
    return {"kernel_release": kernel, "modules": [modules[n] for n in sorted(modules)],
            "candidate_load_order": order, "candidate_unload_order": list(reversed(order)),
            "unresolved_external_dependencies": external,
            "kernel_release_mismatches": mismatches, "softdep_unresolved": soft,
            "signature_metadata_missing": unsigned,
            "dependency_closure_verified": False, "module_abi_verified": False,
            "signatures_verified": False, "live_activation_supported": False}


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("root", type=Path)
    p.add_argument("manifest", type=Path)
    p.add_argument("--kernel", required=True)
    args = p.parse_args()
    print(json.dumps(plan_generation(args.root, json.loads(args.manifest.read_text()),
                                     args.kernel), indent=2, sort_keys=True))


if __name__ == "__main__":
    main()
