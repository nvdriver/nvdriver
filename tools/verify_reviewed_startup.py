#!/usr/bin/env python3
"""Compile a generated post-GSP startup plan and exercise its preflight offline."""
import hashlib
import json
import os
from pathlib import Path
import subprocess
import tempfile

import generation_integration as gen

ROOT = Path(__file__).resolve().parents[1]
# Post-GSP phase only; firmware already started and other domains are
# outside this fixture. These are not assertions about any actual GPU.
STAGES = [
    ("memory", 0), ("memory", 1), ("memory", 2), ("graphics", 0),
    ("scheduler", 0), ("display", 0), ("power_thermal", 0),
    ("copy", 0), ("interrupt_reset", 0),
]

RUST = r'''
use std::num::NonZeroU64;
use nv_rs_core::gpu::{
    capability_contract::{Activation, Capability, Qualification},
    chip_arch::BootId,
    component_manifest::{Candidate, DeviceScope, Firmware, Implementation, Manifest},
    gsp_reviewed_startup::{execute_reviewed, prepare_reviewed, requirement, ReviewedError},
    gsp_runtime_plan::{Bar1Setup, CopySetup, Stage, TelemetrySetup},
    gv100::load::access::PciAddress,
};
include!("contracts.rs");
const STAGES: [Stage; 9] = [
    Stage::Memory { v3: true, copy: CopySetup::ClassDatabase },
    Stage::Bar1(Bar1Setup::Standard), Stage::SystemMemory, Stage::Graphics,
    Stage::DeviceInfo, Stage::Display, Stage::Telemetry(TelemetrySetup::SuppressedForGmc),
    Stage::CopyClassDatabase, Stage::Events,
];
fn main() {
    let scope = DeviceScope {
        pci: PciAddress { domain: 0, bus: 1, slot: 0, function: 0 },
        generation: NonZeroU64::new(1).unwrap(),
        chip: BootId::decode(0, TARGET_BOOT42),
        product: 0xffff, subsystem_vendor: 0xffff, subsystem_device: 0xffff,
        firmware: Firmware::Verified { image_digest: [1;32], abi_digest: [2;32] },
        topology_digest: [3;32], board_limits_digest: [4;32],
    };
    assert_eq!(ORDER, STAGES.map(requirement));
    assert_eq!(CONTRACTS.len(), STAGES.len());
    let providers = STAGES.iter().map(|st| Implementation {
        scope, requirement: requirement(*st), provider: st,
    }).collect::<Vec<_>>();
    for qualification in [Qualification::Offline, Qualification::Physical] {
        // Physical is an intentionally synthetic caller assertion for testing
        // the preflight, not an independently verified hardware claim.
        let candidates = CONTRACTS.iter().map(|c| Candidate {
            scope, contract: *c,
            capability: Capability::Compatible { activation: Activation::Disabled, qualification },
        }).collect::<Vec<_>>();
        let manifest = Manifest::new(scope, &candidates).unwrap();
        let mut calls = Vec::new();
        let result = execute_reviewed(scope, &manifest, ORDER, &providers, |stage| {
            calls.push(stage);
            Ok::<(), i32>(())
        });
        if qualification == Qualification::Offline {
            assert!(result.is_err());
            assert!(calls.is_empty());
            continue;
        }
        assert_eq!(result, Ok(()));
        assert_eq!(calls, STAGES);
        let prepared = prepare_reviewed::<i32>(scope, &manifest, ORDER, &providers).unwrap();
        // Unknown synthetic chip is not silently treated as equivalent to
        // the reviewed new choices.
        assert_eq!(prepared.matches_existing(scope, true), Ok(false));
        let expired = DeviceScope { generation: NonZeroU64::new(2).unwrap(), ..scope };
        assert_eq!(prepared.execute(expired, |_| -> Result<(), i32> {
            panic!("expired prepared plan must not dispatch")
        }), Err(ReviewedError::StaleScope));
        let mut calls = Vec::new();
        let failed = execute_reviewed(scope, &manifest, ORDER, &providers, |stage| {
            calls.push(stage);
            if calls.len() == 4 { Err(-12) } else { Ok(()) }
        });
        assert_eq!(failed, Err(ReviewedError::Provider(-12)));
        assert_eq!(calls, STAGES[..4]);
        let stale = DeviceScope { generation: NonZeroU64::new(2).unwrap(), ..scope };
        assert!(execute_reviewed(stale, &manifest, ORDER, &providers,
            |_| -> Result<(), i32> { panic!("stale scope must not dispatch") }).is_err());
    }
    println!("generated startup contracts={}, ordered provider calls={}, offline and stale scope rejected, failure stops dispatch", CONTRACTS.len(), STAGES.len());
}
'''

def main():
    root = ROOT
    base = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=root, text=True).strip()
    plan = gen.create(root, base, "17:2", "3f:1")
    (root / "target").mkdir(exist_ok=True)
    target = Path(os.environ.get("CARGO_TARGET_DIR", str(root / "target"))).resolve()
    target.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="reviewed-startup-", dir=root / "target") as tmp:
        p = Path(tmp)
        fixture = p / "fixture.txt"
        fixture.write_text("Synthetic post-GSP provider fixture. No real hardware evidence.\n")
        ref = {"path": str(fixture.relative_to(root)), "sha256": hashlib.sha256(fixture.read_bytes()).hexdigest()}
        for c in plan["components"]:
            c.update(decision="absent", evidence=[ref], note="Outside the synthetic post-GSP phase fixture, not a GPU absence claim")
        entries = {(c["kind"], c["instance"]): c for c in plan["components"]}
        for idx, (kind, instance) in enumerate(STAGES):
            c = entries.get((kind, instance))
            if c is None:
                c = dict(kind=kind, instance=instance)
                plan["components"].append(c)
            c.update(decision="reuse", interface=[1, 0], reference_interface=[1, 0], evidence=[ref],
                     note="Synthetic provider choice, not real hardware evidence",
                     requires=[] if idx == 0 else [dict(kind=STAGES[idx-1][0], instance=STAGES[idx-1][1], interface=[1, 0])])
        rendered = gen.render(root, plan)
        (p / "src").mkdir()
        (p / "src/contracts.rs").write_text(rendered)
        (p / "src/main.rs").write_text(RUST)
        (p / "Cargo.toml").write_text(
            '[package]\nname = "nvdriver-reviewed-startup"\nversion = "0.0.0"\nedition = "2024"\n'
            '[dependencies]\nnv-rs-core = { path = ' + json.dumps(str(root / "src/nvidia")) + ' }\n[workspace]\n')
        run = subprocess.run([os.environ.get("CARGO", "cargo"), "run", "--offline", "--quiet",
                             "--manifest-path", str(p / "Cargo.toml")], cwd=root,
                             env=dict(os.environ, CARGO_TARGET_DIR=str(target)), text=True, capture_output=True)
        if run.returncode != 0:
            raise RuntimeError(run.stderr)
        print(run.stdout.strip())
        print("source_sha256=" + hashlib.sha256(rendered.encode()).hexdigest())
        print("Scope: generated post-GSP preflight and simulated providers; no live qualification.")

if __name__ == "__main__":
    main()
