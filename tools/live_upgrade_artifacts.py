"""Read-only staged generation manifest, not an ABI or signature verifier.

Hash explicitly selected files beneath an opened generation directory. Reject
symlinks and non-regular files. A digest is only identity evidence: dependency
closure, signatures, kernel ABI and session compatibility remain separate gates.
"""
import hashlib
import json
import os
from pathlib import Path, PurePosixPath
import stat

KINDS = frozenset(("module", "firmware", "userspace"))
VERSION = 1


def file_digest(root_fd, name):
    if not isinstance(name, str) or not name or "\0" in name:
        raise ValueError("invalid artifact path")
    path = PurePosixPath(name)
    if path.is_absolute() or any(x in ("", ".", "..") for x in name.split("/")):
        raise ValueError("artifact path must be relative and canonical")
    fd = os.dup(root_fd)
    try:
        for part in path.parts[:-1]:
            child = os.open(part, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW, dir_fd=fd)
            os.close(fd)
            fd = child
        # Reject special files before opening; this tool assumes a controlled staging tree.
        selected = os.stat(path.name, dir_fd=fd, follow_symlinks=False)
        if stat.S_ISLNK(selected.st_mode):
            raise OSError("symlink artifact refused")
        if not stat.S_ISREG(selected.st_mode):
            raise ValueError("artifact must be a regular file")
        with os.fdopen(os.open(path.name, os.O_RDONLY | os.O_NONBLOCK | os.O_NOFOLLOW,
                               dir_fd=fd), "rb") as stream:
            before = os.fstat(stream.fileno())
            if not stat.S_ISREG(before.st_mode):
                raise ValueError("artifact must be a regular file")
            digest = hashlib.sha256()
            for block in iter(lambda: stream.read(1024 * 1024), b""):
                digest.update(block)
            after = os.fstat(stream.fileno())
            current = os.stat(path.name, dir_fd=fd, follow_symlinks=False)
            identity = lambda s: (s.st_dev, s.st_ino, s.st_mode, s.st_size,
                                  s.st_mtime_ns, s.st_ctime_ns)
            if (identity(selected) != identity(before) or identity(before) != identity(after)
                    or identity(after) != identity(current)):
                raise ValueError("artifact changed during hashing")
            return {"size": after.st_size, "sha256": digest.hexdigest()}
    finally:
        os.close(fd)


def create_manifest(root, kernel_release, artifacts):
    if not isinstance(kernel_release, str) or not kernel_release.strip():
        raise ValueError("kernel release required")
    if not isinstance(artifacts, dict) or not artifacts:
        raise ValueError("explicit artifact inventory required")
    if not set(artifacts.values()) <= KINDS:
        raise ValueError("unknown artifact category")
    fd = os.open(Path(root), os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
    try:
        entries = [{"path": name, "kind": artifacts[name], **file_digest(fd, name)}
                   for name in sorted(artifacts)]
    finally:
        os.close(fd)
    return {"version": VERSION, "kernel_release": kernel_release, "artifacts": entries}


def verify_manifest(root, manifest, running_kernel):
    if (not isinstance(manifest, dict)
            or set(manifest) != {"version", "kernel_release", "artifacts"}
            or type(manifest["version"]) is not int or manifest["version"] != VERSION
            or manifest["kernel_release"] != running_kernel):
        raise ValueError("manifest schema or kernel release mismatch")
    inventory = {}
    if not isinstance(manifest["artifacts"], list):
        raise ValueError("invalid artifact inventory")
    for entry in manifest["artifacts"]:
        if not isinstance(entry, dict) or set(entry) != {"path", "kind", "size", "sha256"}:
            raise ValueError("invalid artifact record")
        if type(entry["size"]) is not int or entry["size"] < 0:
            raise ValueError("invalid artifact size")
        if entry["path"] in inventory:
            raise ValueError("duplicate artifact path")
        inventory[entry["path"]] = entry["kind"]
    observed = create_manifest(root, running_kernel, inventory)
    if observed != manifest:
        raise ValueError("artifact identity mismatch")
    # Not a trust or eligibility decision.
    return {"selected_artifacts_match": True, "dependency_closure_verified": False,
            "module_abi_verified": False, "signatures_verified": False,
            "live_activation_supported": False}


def main():
    import argparse
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("root", type=Path)
    p.add_argument("--kernel", required=True)
    group = p.add_mutually_exclusive_group(required=True)
    group.add_argument("--inventory", type=Path, help="JSON mapping relative paths to artifact kinds")
    group.add_argument("--verify", type=Path, help="existing manifest to verify")
    args = p.parse_args()
    if args.inventory:
        result = create_manifest(args.root, args.kernel,
                                 json.loads(args.inventory.read_text()))
    else:
        result = verify_manifest(args.root, json.loads(args.verify.read_text()), args.kernel)
    print(json.dumps(result, indent=2, sort_keys=True))


if __name__ == "__main__":
    main()
