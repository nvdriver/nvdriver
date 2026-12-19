#!/usr/bin/env node
// Interactive helper for docs/INSTALL-RTX50-CACHYOS.md. Run it as your own user:
//   node tools/install-wizard/wizard.ts [step] [--dry-run]
import { existsSync } from "node:fs";
import { join, resolve } from "node:path";
import { parseArgs } from "node:util";
import { eligibleGpus, findFirmware, gpuLabel, kernelRelease, moduleLoaded, nvidiaGpus, pins } from "./lib/facts.ts";
import { requiredFirmware } from "./lib/plan.ts";
import { capture, choose, say, type Ctx } from "./lib/run.ts";
import { loadState } from "./lib/state.ts";
import { build } from "./steps/build.ts";
import { doctor } from "./steps/doctor.ts";
import { firmware } from "./steps/firmware.ts";
import { rollback } from "./steps/rollback.ts";
import { takeover } from "./steps/takeover.ts";
import { verify } from "./steps/verify.ts";

const STEPS = {
  doctor: "read-only check of the build environment, GPUs, firmware and kernel health",
  firmware: "download NVIDIA 580.178.04, stage the GSP-RM image and the GB20x boot files (--stage-only: no sudo)",
  build: "make modules; installs and loads nothing",
  trial: "hand the chosen card(s) to nvidia_rs until the next reboot (runs ./install.sh)",
  verify: "first open under a timeout, GSP-RM boot result, nvidia-smi, optional CUDA smoke",
  rollback: "./uninstall.sh and back to the stock driver",
  persist: "after a verified trial of all cards: load nvidia_rs at every boot (AUTOLOAD=1)",
} as const;
type Step = keyof typeof STEPS;

function usage(): string {
  return [
    "usage: node tools/install-wizard/wizard.ts [step] [--dry-run] [--stage-only]",
    "",
    ...Object.entries(STEPS).map(([k, v]) => `  ${k.padEnd(9)} ${v}`),
    "",
    "  --dry-run     print every command that would change the system instead of running it",
    "  --stage-only  firmware step: download, verify and compare, but install nothing",
    "",
    "Without a step, shows where you are and offers the next one.",
  ].join("\n");
}

/** The step that makes sense next, from what is on the machine right now. */
function nextStep(ctx: Ctx): Step {
  const state = loadState(ctx);
  if (requiredFirmware(pins(ctx).version).some((f) => findFirmware(f) === null)) return "firmware";
  const ko = join(ctx.repo, "kernel-open/nvidia_rs.ko");
  const built = existsSync(ko) && capture(["modinfo", "-F", "vermagic", ko]).stdout.split(" ")[0] === kernelRelease();
  if (!built) return "build";
  if (!moduleLoaded("nvidia_rs")) return "trial";
  const bound = nvidiaGpus().filter((g) => g.driver === "nvidia_rs");
  if (bound.some((g) => !state.verified[g.bdf])) return "verify";
  return eligibleGpus().every((g) => state.verified[g.bdf]) ? "persist" : "trial";
}

async function menu(ctx: Ctx): Promise<Step | null> {
  const state = loadState(ctx);
  say(ctx, `nvdriver install wizard, kernel ${kernelRelease()}`);
  for (const g of nvidiaGpus()) {
    const v = state.verified[g.bdf];
    say(ctx, `  ${g.bdf}  ${gpuLabel(g)}  driver=${g.driver ?? "none"}  ${v ? `verified ${v.at.slice(0, 10)} on ${v.kernel}` : "not verified"}`);
  }
  const next = nextStep(ctx);
  const order: Step[] = [next, ...(Object.keys(STEPS) as Step[]).filter((s) => s !== next)];
  if (!process.stdin.isTTY) {
    say(ctx, `\nNext step: ${next}\n\n${usage()}`);
    return null;
  }
  return order[await choose(ctx, "\nWhich step?", order.map((s) => `${s.padEnd(9)} ${STEPS[s]}`))];
}

async function main(): Promise<number> {
  const { values, positionals } = parseArgs({
    allowPositionals: true,
    options: {
      "dry-run": { type: "boolean", default: false },
      "stage-only": { type: "boolean", default: false },
      help: { type: "boolean", short: "h", default: false },
    },
  });
  if (values.help || positionals.length > 1) {
    console.log(usage());
    return values.help ? 0 : 2;
  }
  if (process.getuid?.() === 0) {
    console.error("Run the wizard as your own user, not as root: it calls sudo for the commands that need it,");
    console.error("and a build run as root leaves root-owned files that break later builds.");
    return 2;
  }
  const repo = resolve(import.meta.dirname, "../..");
  const work = join(repo, "target/rtx50-wizard");
  const requested = positionals[0];
  if (requested !== undefined && !(requested in STEPS)) {
    console.error(`unknown step: ${requested}\n\n${usage()}`);
    return 2;
  }
  const stamp = new Date().toISOString().replaceAll(":", "").slice(0, 17);
  const ctx: Ctx = { repo, work, dryRun: values["dry-run"], logFile: join(work, "logs", `${stamp}-${requested ?? "menu"}.log`) };
  const step = (requested as Step | undefined) ?? (await menu(ctx));
  if (step === null) return 0;
  const run: Record<Step, () => Promise<boolean>> = {
    doctor: () => doctor(ctx),
    firmware: () => firmware(ctx, values["stage-only"]),
    build: () => build(ctx),
    trial: () => takeover(ctx, "trial"),
    verify: () => verify(ctx),
    rollback: () => rollback(ctx),
    persist: () => takeover(ctx, "persist"),
  };
  const ok = await run[step]();
  say(ctx, `\nlog: ${ctx.logFile}`);
  return ok ? 0 : 1;
}

process.exitCode = await main();
