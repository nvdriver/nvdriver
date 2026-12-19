// `doctor`: read-only report of everything the other steps depend on.
import { existsSync } from "node:fs";
import { join } from "node:path";
import { healthy } from "../lib/checks.ts";
import {
  gitHead, gpuLabel, kernelRelease, moduleLoaded, nvidiaGpus, otherDisplayGpus,
  readText, rootOwnedCount, stockLoaded, unitActive, userspace, visibleGpuClients,
} from "../lib/facts.ts";
import { hasStockBlacklist } from "../lib/plan.ts";
import { firmwareStates } from "./firmware.ts";
import { capture, have, heading, report, say, type Ctx } from "../lib/run.ts";

export async function doctor(ctx: Ctx): Promise<boolean> {
  let failures = 0;
  const fail = (t: string): void => { failures++; report(ctx, "fail", t); };
  const rel = kernelRelease();

  heading(ctx, "Build environment");
  report(ctx, "info", `kernel ${rel}, nvdriver ${gitHead(ctx.repo)}, node ${process.version}`);
  const pre = capture(["python3", join(ctx.repo, "tools/install_preflight.py")], { cwd: ctx.repo, timeoutMs: 120_000 });
  try {
    const j = JSON.parse(pre.stdout);
    const blockers: string[] = j.observed_build_blockers ?? [];
    if (blockers.length > 0) blockers.forEach((b) => fail(`preflight: ${b}`));
    else report(ctx, "ok", "tools/install_preflight.py reports no build blocker");
    for (const w of (j.warnings ?? []) as string[]) report(ctx, "info", `preflight: ${w}`);
    const sb = j.secure_boot?.state;
    if (sb === "disabled") report(ctx, "ok", "Secure Boot is disabled: no module signing needed");
    else report(ctx, "warn", `Secure Boot is ${sb}: install.sh needs an enrolled MOK (docs/INSTALL.md, step 3)`);
    const f = j.kernel_build?.flags ?? {};
    report(ctx, "info", `kernel build: clang=${f.CONFIG_CC_IS_CLANG} IBT=${f.CONFIG_X86_KERNEL_IBT} MODVERSIONS=${f.CONFIG_MODVERSIONS}`);
  } catch {
    fail(`tools/install_preflight.py did not produce a report (exit ${pre.code})`);
  }
  const want = /channel\s*=\s*"([^"]+)"/.exec(readText(join(ctx.repo, "rust-toolchain.toml")) ?? "")?.[1];
  const rustc = capture(["rustc", "--version"], { cwd: ctx.repo }).stdout.trim();
  if (want && rustc.startsWith(`rustc ${want} `)) report(ctx, "ok", `${rustc.split(" (")[0]} (pinned by rust-toolchain.toml)`);
  else fail(`rustc in the repository is "${rustc || "missing"}", rust-toolchain.toml pins ${want}: install rustup (docs/INSTALL.md, step 2)`);
  const targets = capture(["rustup", "target", "list", "--installed"], { cwd: ctx.repo }).stdout;
  if (targets.includes("x86_64-unknown-none")) report(ctx, "ok", "Rust target x86_64-unknown-none is installed");
  else fail("Rust target missing: rustup target add x86_64-unknown-none");
  for (const tool of ["make", "curl", "zstd", "python3", "sudo", "fuser", "modinfo"]) {
    if (!have(tool)) fail(`command not found: ${tool}`);
  }
  const owned = rootOwnedCount(ctx.repo);
  if (owned === 0) report(ctx, "ok", "no root-owned files in the checkout");
  else {
    fail(`${owned} root-owned files in the checkout (left by a build run with sudo): the build will stop with "Permission denied"`);
    say(ctx, `       fix: sudo chown -R "$(id -un):$(id -gn)" ${ctx.repo}`);
    say(ctx, "       then never run make or ./install.sh with sudo; install.sh calls sudo itself where needed");
  }

  heading(ctx, "GPUs");
  const gpus = nvidiaGpus();
  if (gpus.length === 0) fail("no NVIDIA GPU found");
  for (const g of gpus) {
    report(ctx, "info", `${g.bdf}  ${gpuLabel(g)}  driver=${g.driver ?? "none"}`);
    if (!g.known) report(ctx, "warn", `  10de:${g.deviceId.slice(2)} is not an RTX 50 model this wizard knows; use docs/INSTALL.md for it`);
    else say(ctx, `       evidence on record: ${g.known.evidence}`);
    if (g.connected.length > 0 || g.bootVga) {
      report(ctx, "warn", `  a display is attached (${g.connected.join(", ") || "firmware console"}): this wizard only handles compute-only cards`);
    }
  }
  const others = otherDisplayGpus();
  if (others.length > 0) report(ctx, "ok", `console and desktop stay on other GPUs (${others.join(", ")})`);
  else report(ctx, "warn", "no other display device found: you would lose the local console during a trial");

  heading(ctx, "Firmware and userspace");
  try {
    for (const f of await firmwareStates(ctx)) {
      if (f.state === "missing") fail(`${f.rel} is missing: run the "firmware" step`);
      else if (f.state === "differs") fail(`${f.at} is not the file from NVIDIA's package: run the "firmware" step, it sets the stray copy aside`);
      else if (f.state === "same") report(ctx, "ok", `${f.rel} is byte-identical to NVIDIA's (${f.at})`);
      else report(ctx, "warn", `${f.rel} is present at ${f.at} but was not compared (${f.state === "compressed" ? "compressed copy" : 'run the "firmware" step to check it'})`);
    }
  } catch (e) {
    fail((e as Error).message);
  }
  const us = userspace();
  if (us === null) report(ctx, "warn", "no libcuda.so.1 found: nvidia-smi and CUDA need the distribution's nvidia-utils package");
  else {
    if (us.version) report(ctx, "info", `NVIDIA userspace ${us.version} (kept as is; install.sh warns when it is outside the supported profiles)`);
    else report(ctx, "warn", `libcuda.so.1 points at ${us.target}, which is not a packaged libcuda.so.<version> file`);
    for (const f of us.modified) report(ctx, "warn", `${f} no longer matches the nvidia-utils package (modified after installation)`);
    if (us.version === null || us.modified.length > 0) {
      say(ctx, "       a modified or hand-swapped libcuda makes a CUDA failure impossible to attribute to the driver;");
      say(ctx, "       `sudo pacman -S nvidia-utils` restores the packaged files (your call, the wizard does not do it)");
    }
  }

  heading(ctx, "Current driver state");
  report(ctx, "info", `stock nvidia loaded: ${stockLoaded() ? "yes" : "no"}; nvidia_rs loaded: ${moduleLoaded("nvidia_rs") ? "yes" : "no"}`);
  const ko = join(ctx.repo, "kernel-open/nvidia_rs.ko");
  if (existsSync(ko)) {
    const vm = capture(["modinfo", "-F", "vermagic", ko]).stdout.split(" ")[0];
    report(ctx, vm === rel ? "ok" : "warn", `kernel-open/nvidia_rs.ko is built for ${vm || "?"}${vm === rel ? "" : ` (running ${rel}): run the "build" step`}`);
  } else report(ctx, "info", 'nvidia_rs.ko is not built yet: run the "build" step');
  const conf = readText("/etc/modprobe.d/nvdriver.conf");
  if (conf === null) report(ctx, "info", "no earlier nvdriver configuration in /etc/modprobe.d");
  else report(ctx, hasStockBlacklist(conf) ? "warn" : "info",
    `/etc/modprobe.d/nvdriver.conf exists${hasStockBlacklist(conf) ? " and blacklists stock nvidia (AUTOLOAD=1 install)" : " (options only)"}`);
  const clients = visibleGpuClients();
  for (const c of clients) report(ctx, "info", `GPU in use by pid ${c.pid} (${c.comm}); stop it before a trial`);
  if (unitActive("nvidia-persistenced")) report(ctx, "info", "nvidia-persistenced is running; the trial step stops it");
  if (clients.length === 0) report(ctx, "info", "no GPU client visible to this user (the trial step scans all users with sudo)");

  heading(ctx, "Kernel health");
  if (!(await healthy(ctx))) failures++;

  say(ctx, failures === 0 ? "\nDoctor found nothing blocking." : `\nDoctor found ${failures} blocking item(s); fix them before going on.`);
  return failures === 0;
}
