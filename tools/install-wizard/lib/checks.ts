// Checks shared by several steps: kernel health and "who still has the GPUs open".
import { existsSync, readdirSync } from "node:fs";
import { decodeTaint, fatalTaint, newFatalTaint } from "./plan.ts";
import { stuckTasks, taint, visibleGpuClients, type Gpu } from "./facts.ts";
import { capture, pause, report, say, type Ctx } from "./run.ts";

/**
 * Kernel health gate, run before and after everything that touches a GPU. With a baseline only
 * taint bits that appeared since then count. A failure means: stop, do not open another GPU node.
 */
export async function healthy(ctx: Ctx, baselineTaint?: number): Promise<boolean> {
  const now = taint();
  const bad = baselineTaint === undefined ? fatalTaint(now) : newFatalTaint(baselineTaint, now);
  let ok = true;
  if (bad !== 0) {
    report(ctx, "fail", `kernel taint ${now} has ${decodeTaint(bad).join(", ")}${baselineTaint === undefined ? "" : " since the trial started"}`);
    ok = false;
  } else {
    report(ctx, "ok", `kernel taint ${now}: ${decodeTaint(now).join(", ") || "clean"} (nothing fatal)`);
  }
  const stuck = await stuckTasks();
  if (stuck.length > 0) {
    report(ctx, "fail", "driver tasks stuck in uninterruptible sleep:");
    for (const t of stuck) say(ctx, `       pid ${t.pid} tid ${t.tid} ${t.comm} waiting in ${t.wchan}`);
    ok = false;
  } else {
    report(ctx, "ok", "no driver task stuck in uninterruptible sleep");
  }
  if (!ok) {
    say(ctx, [
      "",
      "Stop here. Do not run nvidia-smi, CUDA programs or this wizard's GPU steps again: each one can",
      "become another unkillable process. From a root shell that is already open:",
      "  sudo sh tools/emergency_reboot.sh --capture    # saves task stacks under reports/",
      "  sudo sh tools/emergency_reboot.sh --confirm    # restarts through sysrq, not through systemd",
      "The wizard never reboots the machine itself.",
    ].join("\n"));
  }
  return ok;
}

export type Clients = { state: "none" } | { state: "busy"; lines: string[] } | { state: "error"; detail: string };

/**
 * Processes holding the NVIDIA device nodes or the cards' DRM nodes, across all users
 * (`sudo fuser`). A scan that fails is reported as an error, never as "nobody".
 */
export function gpuClients(ctx: Ctx, gpus: Gpu[]): Clients {
  if (ctx.dryRun) {
    // No sudo under --dry-run: only this user's processes are visible.
    const mine = visibleGpuClients();
    return mine.length === 0
      ? { state: "none" }
      : { state: "busy", lines: mine.map((c) => `pid ${c.pid} ${c.comm} (this user only; the real run scans all users)`) };
  }
  const nodes = [
    ...(existsSync("/dev") ? readdirSync("/dev").filter((n) => /^nvidia/.test(n)).map((n) => `/dev/${n}`) : []),
    ...gpus.flatMap((g) => g.drmNodes).filter((n) => existsSync(n)),
  ];
  if (nodes.length === 0) return { state: "none" };
  const r = capture(["sudo", "fuser", ...nodes], { timeoutMs: 120_000 });
  const pids = [...new Set(r.stdout.split(/\s+/).filter((p) => /^\d+$/.test(p)))];
  if (r.code === 0 && pids.length > 0) {
    const ps = capture(["ps", "-o", "pid=,user=,args=", "-p", pids.join(",")]).stdout.trim();
    return { state: "busy", lines: ps ? ps.split("\n").map((l) => l.trim().slice(0, 160)) : pids.map((p) => `pid ${p}`) };
  }
  // fuser exits 1 both for "no process" and for errors; only a silent exit 1 means nobody.
  const noise = r.stderr.split("\n").filter((l) => l.trim() !== "" && !/^\/dev\/\S+:\s*$/.test(l));
  if (r.code === 1 && pids.length === 0 && noise.length === 0) return { state: "none" };
  return { state: "error", detail: (r.stderr.trim() || `fuser exit ${r.code}`).slice(0, 400) };
}

/** Loops until no process holds the GPUs. False when the scan failed or nobody can be asked. */
export async function waitForNoClients(ctx: Ctx, gpus: Gpu[]): Promise<boolean> {
  for (;;) {
    const c = gpuClients(ctx, gpus);
    if (c.state === "none") {
      report(ctx, "ok", "no process holds the NVIDIA device nodes");
      return true;
    }
    if (c.state === "error") {
      report(ctx, "fail", `could not scan for GPU clients, so it is not safe to go on: ${c.detail}`);
      return false;
    }
    report(ctx, "warn", "these processes still hold the GPUs; stop them yourself (the wizard does not kill anything):");
    for (const l of c.lines) say(ctx, `       ${l}`);
    if (ctx.dryRun) return true;
    if (!process.stdin.isTTY) return false;
    await pause(ctx, "Stop them, then rescan");
  }
}
