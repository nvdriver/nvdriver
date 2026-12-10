#!/usr/bin/env python3
"""Stock-vs-Rust VFIO Parity & Telemetry Diff Bench.

Runs the exact same workload inside disposable QEMU/KVM VFIO VMs on the same GPU
under `--driver stock` and `--driver rust` via `tools/vm/run_vfio_guest.py`,
collects `nvidia-smi -q -x`, `/sys/class/hwmon`, GSP/driver init latency, VRAM
overhead, power, and workload results, and diffs every field into a JSON report.

Supports `--compare-only` to diff previously captured VFIO guest logs/reports
offline without touching any GPU.
"""
from __future__ import annotations

import argparse
import json
import re
import subprocess
import sys
import xml.etree.ElementTree as ET
from pathlib import Path
from typing import Any

ROOT = Path(__file__).resolve().parents[2]
RUN_VFIO = ROOT / "tools/vm/run_vfio_guest.py"

SMI_XML_START = "NV_PARITY_SMI_XML_START"
SMI_XML_END = "NV_PARITY_SMI_XML_END"
HWMON_START = "NV_PARITY_HWMON_START"
HWMON_END = "NV_PARITY_HWMON_END"

GSP_UP_RE = re.compile(r"ga10x:\s*GSP-RM up:.*?result\s+([0-9a-fA-F]+)\s+")
PARITY_LINE_RE = re.compile(r"^\s*(PASS|FAIL|SKIP)\s+([A-Za-z0-9_.:-]+)(?:\s+(.*))?$")

VOLATILE_SMI_FIELDS = {
    "timestamp",
    "driver_version",
    "cuda_version",
    "temperature.gpu_temp",
    "temperature.memory_temp",
    "gpu_power_readings.power_draw",
    "gpu_power_readings.instant_power_draw",
    "gpu_power_readings.average_power_draw",
    "power_readings.power_draw",
    "utilization.gpu_util",
    "utilization.memory_util",
    "fb_memory_usage.reserved",
    "fb_memory_usage.used",
    "fb_memory_usage.free",
    # Change between two runs of the same driver (load, power state, link power saving).
    "clocks",
    "clocks_event_reasons",
    "clocks_event_reasons_counters",
    "clocks_throttle_reasons",
    "performance_state",
    "gpu_power_readings.power_state",
    "power_readings.power_state",
    "voltage",
    "fan_speed",
    "pci.rx_util",
    "pci.tx_util",
    "pci.pci_gpu_link_info.pcie_gen.current_link_gen",
    "pci.pci_gpu_link_info.link_widths.current_link_width",
}


def extract_block(text: str, start_marker: str, end_marker: str) -> str | None:
    s_idx = text.find(start_marker)
    if s_idx < 0:
        return None
    s_idx += len(start_marker)
    e_idx = text.find(end_marker, s_idx)
    if e_idx < 0:
        return None
    return text[s_idx:e_idx].strip()


def _xml_to_dict(elem: ET.Element) -> Any:
    children = list(elem)
    if not children:
        text = (elem.text or "").strip()
        return text
    out: dict[str, Any] = {}
    for ch in children:
        val = _xml_to_dict(ch)
        if ch.tag in out:
            existing = out[ch.tag]
            if isinstance(existing, list):
                existing.append(val)
            else:
                out[ch.tag] = [existing, val]
        else:
            out[ch.tag] = val
    return out


def parse_nvidia_smi_xml(xml_text: str) -> dict[str, Any]:
    """Parse `nvidia-smi -q -x` output into a normalized dictionary."""
    if not xml_text or "<nvidia_smi_log>" not in xml_text:
        return {}
    start = xml_text.index("<nvidia_smi_log>")
    end = xml_text.rfind("</nvidia_smi_log>")
    if end < 0:
        return {}
    try:
        root = ET.fromstring(xml_text[start : end + len("</nvidia_smi_log>")])
    except ET.ParseError:
        return {}
    gpus = [_xml_to_dict(gpu) for gpu in root.findall("gpu") if len(gpu)]
    if not gpus:
        return {}
    return {
        "driver_version": root.findtext("driver_version"),
        "cuda_version": root.findtext("cuda_version"),
        "attached_gpus": root.findtext("attached_gpus"),
        "gpus": gpus,
    }


def parse_hwmon_block(block: str) -> dict[str, dict[str, str]]:
    """Parse `hwmon_name[@gpu_id]:channel=value` lines emitted inside the guest."""
    devices: dict[str, dict[str, str]] = {}
    for raw_line in block.splitlines():
        line = raw_line.strip()
        if not line or "=" not in line or ":" not in line:
            continue
        lhs, val = line.split("=", 1)
        if ":" not in lhs:
            continue
        dev_key, chan = lhs.rsplit(":", 1)
        devices.setdefault(dev_key.strip(), {})[chan.strip()] = val.strip()
    return devices


def parse_workload_summary(log_text: str) -> dict[str, Any]:
    """Extract JSON suite results and PASS/FAIL/SKIP status lines from a guest serial log."""
    suite_json: dict[str, Any] | None = None
    checks: dict[str, dict[str, str]] = {}
    for raw_line in log_text.splitlines():
        s = raw_line.strip()
        if s.startswith("{") and s.endswith("}") and '"passed":' in s:
            try:
                parsed = json.loads(s)
                if isinstance(parsed, dict):
                    suite_json = parsed
            except json.JSONDecodeError:
                pass
        m = PARITY_LINE_RE.match(s)
        if m:
            checks[m.group(2)] = {"status": m.group(1), "detail": (m.group(3) or "").strip()}
    gsp_match = GSP_UP_RE.search(log_text)
    gsp_init_ms = int(gsp_match.group(1), 16) if gsp_match else None
    return {
        "suite_json": suite_json,
        "checks": checks,
        "gsp_init_ms": gsp_init_ms,
        "counts": {
            "pass": sum(1 for v in checks.values() if v["status"] == "PASS"),
            "fail": sum(1 for v in checks.values() if v["status"] == "FAIL"),
            "skip": sum(1 for v in checks.values() if v["status"] == "SKIP"),
        },
    }


def _parse_num_unit(val: Any) -> float | None:
    if not isinstance(val, str):
        return None
    m = re.match(r"^\s*(-?\d+(?:\.\d+)?)\s*(?:MiB|GiB|W|C|MHz|%)?\s*$", val)
    return float(m.group(1)) if m else None


def extract_telemetry_metrics(
    smi: dict[str, Any],
    hwmon: dict[str, dict[str, str]],
    report: dict[str, Any],
    log_text: str,
    prefix_gpu_id: bool | None = None,
) -> dict[str, Any]:
    summary = parse_workload_summary(log_text)
    gpus = smi.get("gpus") or []
    gpu0 = gpus[0] if gpus else {}
    fb = gpu0.get("fb_memory_usage") or {}
    pwr = gpu0.get("gpu_power_readings") or gpu0.get("power_readings") or {}
    matched_devs = [
        (k, v) for k, v in sorted(hwmon.items())
        if k == "nvdriver" or k.startswith("nvdriver@")
    ]
    if not matched_devs:
        matched_devs = [
            (k, v) for k, v in sorted(hwmon.items())
            if k == "nvidia" or k.startswith("nvidia@")
        ]
    nv_hwmon: dict[str, str] = {}
    if prefix_gpu_id is None:
        prefix_gpu_id = len(matched_devs) > 1 or any("@" in k for k, _ in matched_devs)
    for dev_key, chans in matched_devs:
        gpu_id = dev_key.split("@", 1)[1] if "@" in dev_key else dev_key
        for chan, val in chans.items():
            full_chan = f"{gpu_id}/{chan}" if prefix_gpu_id else chan
            nv_hwmon[full_chan] = val
    return {
        "elapsed_ms": report.get("elapsed_ms"),
        "gsp_init_ms": summary["gsp_init_ms"],
        "reserved_vram_mib": _parse_num_unit(fb.get("reserved")),
        "total_vram_mib": _parse_num_unit(fb.get("total")),
        "power_draw_w": _parse_num_unit(pwr.get("power_draw") or pwr.get("average_power_draw")),
        "hwmon_channels": sorted(nv_hwmon.keys()),
        "hwmon_values": {k: nv_hwmon[k] for k in sorted(nv_hwmon.keys())},
        "hwmon_channel_count": len(nv_hwmon),
        "workload_counts": summary["counts"],
    }


def diff_nested(
    stock: Any,
    rust: Any,
    *,
    prefix: str = "",
    volatile_fields: set[str] | None = None,
) -> tuple[list[dict[str, Any]], list[dict[str, Any]]]:
    """Diff two nested dicts/lists, separating strict mismatches from volatile telemetry deltas."""
    volatile = volatile_fields if volatile_fields is not None else VOLATILE_SMI_FIELDS
    strict: list[dict[str, Any]] = []
    vol_deltas: list[dict[str, Any]] = []

    def is_vol(path: str) -> bool:
        # A volatile entry names a field or a whole subtree, matched on whole path segments.
        dotted = f".{path}."
        return any(f".{vf}." in dotted for vf in volatile)

    if isinstance(stock, dict) and isinstance(rust, dict):
        for k in sorted(set(stock.keys()) | set(rust.keys())):
            path = f"{prefix}.{k}" if prefix else k
            if k not in stock:
                entry = {"field": path, "stock": None, "rust": rust[k]}
                (vol_deltas if is_vol(path) else strict).append(entry)
            elif k not in rust:
                entry = {"field": path, "stock": stock[k], "rust": None}
                (vol_deltas if is_vol(path) else strict).append(entry)
            else:
                s_sub, v_sub = diff_nested(stock[k], rust[k], prefix=path, volatile_fields=volatile)
                strict.extend(s_sub)
                vol_deltas.extend(v_sub)
    elif isinstance(stock, list) and isinstance(rust, list):
        if len(stock) != len(rust):
            strict.append({"field": f"{prefix}.length", "stock": len(stock), "rust": len(rust)})
        for idx, (s_item, r_item) in enumerate(zip(stock, rust)):
            s_sub, v_sub = diff_nested(s_item, r_item, prefix=f"{prefix}[{idx}]", volatile_fields=volatile)
            strict.extend(s_sub)
            vol_deltas.extend(v_sub)
    elif stock != rust:
        entry = {"field": prefix, "stock": stock, "rust": rust}
        (vol_deltas if is_vol(prefix) else strict).append(entry)
    return strict, vol_deltas


def build_guest_probe_command(workload_cmd: str) -> str:
    """Wrap `workload_cmd` inside a guest shell snippet that also captures nvidia-smi XML & hwmon."""
    hwmon_probe = (
        f'echo "{HWMON_START}"; '
        'for h in /sys/class/hwmon/hwmon*; do '
        '[ -r "$h/name" ] || continue; '
        'hn=$(cat "$h/name" 2>/dev/null); '
        'dev_id=$(basename "$(readlink -f "$h/device" 2>/dev/null)" 2>/dev/null || basename "$h"); '
        'for f in "$h"/*_input "$h"/*_average "$h"/*_mhz "$h"/*_pct "$h"/*_cap; do '
        '[ -r "$f" ] || continue; '
        'val=$(cat "$f" 2>/dev/null); '
        'echo "$hn@$dev_id:${f##*/}=$val"; '
        'done; '
        'done; '
        f'echo "{HWMON_END}"'
    )
    smi_probe = (
        f'echo "{SMI_XML_START}"; '
        'nvidia-smi -q -x 2>/dev/null || true; '
        f'echo "{SMI_XML_END}"'
    )
    return f"( {workload_cmd}; WL_RC=$?; {smi_probe}; {hwmon_probe}; exit $WL_RC )"


def resolve_default_workload_cmd() -> str:
    cuda_smoke = ROOT / "tools/vm/ga10x_cuda_smoke.py"
    if cuda_smoke.is_file():
        return (
            "LD_LIBRARY_PATH=/repo/target/stock-580.178.04/userspace:/usr/lib/x86_64-linux-gnu "
            "python3 /repo/tools/vm/ga10x_cuda_smoke.py"
        )
    return '/repo/target/hardware-hello/cuda-parity-suite /repo/target/hardware-hello/native_hello.sm70.cubin "$GPU_BDF"'


def compare_artifacts(
    stock_report: dict[str, Any],
    stock_log: str,
    rust_report: dict[str, Any],
    rust_log: str,
) -> dict[str, Any]:
    """Compare stock vs rust VFIO guest reports and serial logs into a structured diff."""
    stock_smi = parse_nvidia_smi_xml(extract_block(stock_log, SMI_XML_START, SMI_XML_END) or stock_log)
    rust_smi = parse_nvidia_smi_xml(extract_block(rust_log, SMI_XML_START, SMI_XML_END) or rust_log)
    stock_hwmon = parse_hwmon_block(extract_block(stock_log, HWMON_START, HWMON_END) or "")
    rust_hwmon = parse_hwmon_block(extract_block(rust_log, HWMON_START, HWMON_END) or "")

    stock_wl = parse_workload_summary(stock_log)
    rust_wl = parse_workload_summary(rust_log)

    if stock_smi and rust_smi:
        smi_strict, smi_volatile = diff_nested(stock_smi, rust_smi, prefix="smi")
    else:
        smi_strict = [{"field": "smi", "stock": bool(stock_smi), "rust": bool(rust_smi)}]
        smi_volatile = []
    suite_strict: list[dict[str, Any]] = []
    if stock_wl["suite_json"] is not None or rust_wl["suite_json"] is not None:
        suite_strict, _ = diff_nested(
            stock_wl["suite_json"] or {},
            rust_wl["suite_json"] or {},
            prefix="suite",
            volatile_fields={"elapsed_ms", "duration_ms"},
        )

    check_regressions: list[dict[str, Any]] = []
    all_checks = sorted(set(stock_wl["checks"].keys()) | set(rust_wl["checks"].keys()))
    for chk in all_checks:
        s_st = stock_wl["checks"].get(chk, {}).get("status")
        r_st = rust_wl["checks"].get(chk, {}).get("status")
        if s_st == "PASS" and r_st != "PASS":
            check_regressions.append({"check": chk, "stock": s_st, "rust": r_st})
        elif r_st == "FAIL":
            check_regressions.append({"check": chk, "stock": s_st, "rust": r_st})

    if stock_hwmon and rust_hwmon:
        s_tagged = any("@" in k for k in stock_hwmon)
        r_tagged = any("@" in k for k in rust_hwmon)
        if s_tagged and r_tagged:
            s_prefix: bool | None = True
            r_prefix: bool | None = True
        else:
            s_prefix = None if len(stock_hwmon) > 1 else False
            r_prefix = None if len(rust_hwmon) > 1 else False
    else:
        s_prefix = None
        r_prefix = None
    stock_metrics = extract_telemetry_metrics(stock_smi, stock_hwmon, stock_report, stock_log, prefix_gpu_id=s_prefix)
    rust_metrics = extract_telemetry_metrics(rust_smi, rust_hwmon, rust_report, rust_log, prefix_gpu_id=r_prefix)

    passed = (
        bool(stock_report.get("passed"))
        and bool(rust_report.get("passed"))
        and len(smi_strict) == 0
        and len(suite_strict) == 0
        and len(check_regressions) == 0
    )
    return {
        "passed": passed,
        "stock": {
            "passed": bool(stock_report.get("passed")),
            "clean_unload": stock_report.get("clean_unload"),
            "metrics": stock_metrics,
        },
        "rust": {
            "passed": bool(rust_report.get("passed")),
            "clean_unload": rust_report.get("clean_unload"),
            "metrics": rust_metrics,
        },
        "perf_delta": {
            "elapsed_ms_diff": (
                round(rust_metrics["elapsed_ms"] - stock_metrics["elapsed_ms"], 1)
                if stock_metrics["elapsed_ms"] is not None and rust_metrics["elapsed_ms"] is not None
                else None
            ),
            "reserved_vram_mib_diff": (
                round(rust_metrics["reserved_vram_mib"] - stock_metrics["reserved_vram_mib"], 2)
                if stock_metrics["reserved_vram_mib"] is not None and rust_metrics["reserved_vram_mib"] is not None
                else None
            ),
            "power_draw_w_diff": (
                round(rust_metrics["power_draw_w"] - stock_metrics["power_draw_w"], 2)
                if stock_metrics["power_draw_w"] is not None and rust_metrics["power_draw_w"] is not None
                else None
            ),
        },
        "strict_diffs": smi_strict + suite_strict,
        "check_regressions": check_regressions,
        "volatile_deltas": smi_volatile,
        "hwmon_diff": {
            "stock_channels": stock_metrics["hwmon_channels"],
            "rust_channels": rust_metrics["hwmon_channels"],
            "stock_values": stock_metrics["hwmon_values"],
            "rust_values": rust_metrics["hwmon_values"],
            "value_diffs": [
                {
                    "channel": ch,
                    "stock": stock_metrics["hwmon_values"][ch],
                    "rust": rust_metrics["hwmon_values"][ch],
                }
                for ch in sorted(set(stock_metrics["hwmon_values"]) & set(rust_metrics["hwmon_values"]))
                if stock_metrics["hwmon_values"][ch] != rust_metrics["hwmon_values"][ch]
            ],
            "missing_in_rust": sorted(set(stock_metrics["hwmon_channels"]) - set(rust_metrics["hwmon_channels"])),
            "extra_in_rust": sorted(set(rust_metrics["hwmon_channels"]) - set(stock_metrics["hwmon_channels"])),
        },
    }


def run_vfio_arm(
    driver: str,
    bdfs: list[str],
    guest_cmd: str,
    *,
    timeout: int,
    rombar_off: bool,
    romfile: str | None,
    stock_kmods_dir: str | None,
    acpi_pr3: bool,
    with_companions: bool,
    modparams: str,
    report_out: Path,
    log_out: Path,
) -> tuple[dict[str, Any], str]:
    cmd = [
        sys.executable,
        str(RUN_VFIO),
        "--driver",
        driver,
        "--timeout",
        str(timeout),
        "--report-out",
        str(report_out),
        "--log-out",
        str(log_out),
        "--cmd",
        guest_cmd,
    ]
    for b in bdfs:
        cmd += ["--bdf", b]
    if rombar_off:
        cmd.append("--rombar-off")
    if romfile:
        cmd += ["--romfile", romfile]
    if stock_kmods_dir and driver == "stock":
        cmd += ["--stock-kmods-dir", stock_kmods_dir]
    if acpi_pr3:
        cmd.append("--acpi-pr3")
    if with_companions:
        cmd.append("--with-companions")
    if modparams:
        cmd += ["--modparams", modparams]

    # run_vfio_guest.py writes these only when it finishes; never read a previous run's files.
    report_out.unlink(missing_ok=True)
    log_out.unlink(missing_ok=True)
    proc = subprocess.run(cmd, capture_output=True, text=True)
    if not report_out.is_file():
        raise RuntimeError(
            f"run_vfio_guest.py ({driver}) failed without report (rc={proc.returncode}):\n{proc.stdout}\n{proc.stderr}"
        )
    report = json.loads(report_out.read_text())
    log_text = log_out.read_text(errors="replace") if log_out.is_file() else ""
    return report, log_text


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description="Run or diff stock vs rust VFIO parity & telemetry")
    ap.add_argument("--bdf", action="append", default=None, help="PCI BDF to test (default: 0000:b3:00.0)")
    ap.add_argument("--cmd", default=None, help="Guest workload command (auto-detects ga10x_cuda_smoke or cuda-parity-suite)")
    ap.add_argument("--timeout", type=int, default=120)
    ap.add_argument("--rombar-off", action="store_true")
    ap.add_argument("--romfile", default=None)
    ap.add_argument("--stock-kmods-dir", default=None)
    ap.add_argument("--acpi-pr3", action="store_true")
    ap.add_argument("--with-companions", action="store_true")
    ap.add_argument("--modparams", default="")
    ap.add_argument("--compare-only", action="store_true", help="Diff existing --stock-report/--rust-report & logs without running QEMU")
    ap.add_argument("--stock-report", default=None)
    ap.add_argument("--stock-log", default=None)
    ap.add_argument("--rust-report", default=None)
    ap.add_argument("--rust-log", default=None)
    ap.add_argument("-o", "--output", default=None, help="Output JSON report path")
    args = ap.parse_args(argv)

    bdfs = list(args.bdf) if args.bdf else ["0000:b3:00.0"]

    if args.compare_only:
        if not (args.stock_report and args.rust_report):
            ap.error("--compare-only requires --stock-report and --rust-report")
        s_rep = json.loads(Path(args.stock_report).read_text())
        r_rep = json.loads(Path(args.rust_report).read_text())
        if not args.bdf:
            captured_bdfs = r_rep.get("bdfs") or s_rep.get("bdfs")
            if isinstance(captured_bdfs, list) and captured_bdfs:
                bdfs = [str(b) for b in captured_bdfs]
        s_log_path = Path(args.stock_log or s_rep.get("log", ""))
        r_log_path = Path(args.rust_log or r_rep.get("log", ""))
        for log_path in (s_log_path, r_log_path):
            if not log_path.is_file():
                ap.error(f"guest log not found: {log_path} (pass --stock-log/--rust-log)")
        s_log = s_log_path.read_text(errors="replace")
        r_log = r_log_path.read_text(errors="replace")
        tag = "-".join(b.replace(":", "_").replace(".", "_") for b in bdfs)
        out_path = Path(args.output) if args.output else ROOT / f"reports/vfio-parity-diff-{tag}.json"
        out_path.parent.mkdir(parents=True, exist_ok=True)
    else:
        tag = "-".join(b.replace(":", "_").replace(".", "_") for b in bdfs)
        out_path = Path(args.output) if args.output else ROOT / f"reports/vfio-parity-diff-{tag}.json"
        out_path.parent.mkdir(parents=True, exist_ok=True)
        workload_cmd = args.cmd or resolve_default_workload_cmd()
        probe_cmd = build_guest_probe_command(workload_cmd)
        s_rep_path = ROOT / f"reports/vfio-guest-{tag}-stock.json"
        s_log_path = ROOT / f"reports/vfio-guest-{tag}-stock.log"
        r_rep_path = ROOT / f"reports/vfio-guest-{tag}-rust.json"
        r_log_path = ROOT / f"reports/vfio-guest-{tag}-rust.log"
        s_rep, s_log = run_vfio_arm(
            "stock",
            bdfs,
            probe_cmd,
            timeout=args.timeout,
            rombar_off=args.rombar_off,
            romfile=args.romfile,
            stock_kmods_dir=args.stock_kmods_dir,
            acpi_pr3=args.acpi_pr3,
            with_companions=args.with_companions,
            modparams=args.modparams,
            report_out=s_rep_path,
            log_out=s_log_path,
        )
        r_rep, r_log = run_vfio_arm(
            "rust",
            bdfs,
            probe_cmd,
            timeout=args.timeout,
            rombar_off=args.rombar_off,
            romfile=args.romfile,
            stock_kmods_dir=None,
            acpi_pr3=args.acpi_pr3,
            with_companions=args.with_companions,
            modparams=args.modparams,
            report_out=r_rep_path,
            log_out=r_log_path,
        )

    diff_report = compare_artifacts(s_rep, s_log, r_rep, r_log)
    diff_report["bdfs"] = bdfs
    out_path.write_text(json.dumps(diff_report, indent=2) + "\n")
    print(json.dumps(diff_report, indent=2))
    return 0 if diff_report["passed"] else 1


if __name__ == "__main__":
    raise SystemExit(main())
