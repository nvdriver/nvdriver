// `verify`: first open, GSP-RM boot result, nvidia-smi, optional CUDA smoke. Each command that
// opens a GPU node runs under its own timeout, and a timeout ends the step: it is never retried.
import { readdirSync } from "node:fs";
import { join } from "node:path";
import { healthy } from "../lib/checks.ts";
import { eligibleGpus, gitHead, gpuLabel, kernelRelease, nvidiaGpus, readText, rmapiGpuNodes } from "../lib/facts.ts";
import { parseGspUp } from "../lib/plan.ts";
import { capture, confirm, exec, heading, report, say, type Ctx } from "../lib/run.ts";
import { loadState, saveState } from "../lib/state.ts";

function kernelLog(): string {
  const plain = capture(["dmesg"]);
  return plain.code === 0 ? plain.stdout : capture(["sudo", "dmesg"], { timeoutMs: 120_000 }).stdout;
}

function stop(ctx: Ctx, what: string): false {
  report(ctx, "fail", `${what} timed out. This is a stop signal, not something to retry.`);
  say(ctx, "Do not open the GPU again. Look at `sudo dmesg | tail -50`; if a task is stuck, a reboot is the way out");
  say(ctx, "(sudo sh tools/emergency_reboot.sh --capture, then --confirm). The stock driver returns on that boot.");
  return false;
}

export async function verify(ctx: Ctx): Promise<boolean> {
  heading(ctx, "Verify nvidia_rs on the bound cards");
  const state = loadState(ctx);
  const baseline = state.active?.baselineTaint;
  const bound = nvidiaGpus().filter((g) => g.driver === "nvidia_rs");
  if (bound.length === 0 && !ctx.dryRun) {
    report(ctx, "fail", 'no GPU is bound to nvidia_rs: run the "trial" step first');
    return false;
  }
  for (const g of bound) report(ctx, "info", `${g.bdf} ${gpuLabel(g)} is bound to nvidia_rs`);
  if (!(await healthy(ctx, baseline))) return false;

  heading(ctx, "First open (boots GSP-RM on the card)");
  const nodes = ctx.dryRun ? ["/dev/nvidia-rs-rmapi-gpu0"] : rmapiGpuNodes();
  if (nodes.length !== bound.length && !ctx.dryRun) {
    report(ctx, "warn", `${bound.length} card(s) bound but ${nodes.length} /dev/nvidia-rs-rmapi-gpu* node(s)`);
  }
  for (const node of nodes) {
    const r = await exec(ctx, ["sh", "-c", 'exec 3<>"$1"', "sh", node], { mutates: true, timeoutSec: 45 });
    if (r.timedOut) return stop(ctx, `opening ${node}`);
    if (r.code !== 0) {
      report(ctx, "fail", `opening ${node} failed (exit ${r.code}); last driver lines:`);
      say(ctx, kernelLog().split("\n").filter((l) => l.includes("nvidia_rs")).slice(-30).join("\n"));
      return false;
    }
  }
  if (!(await healthy(ctx, baseline))) return false;

  if (!ctx.dryRun) {
    const up = parseGspUp(kernelLog());
    let booted = true;
    for (const g of bound) {
      const u = up.get(g.bdf);
      if (u && u.result === 0) report(ctx, "ok", `${g.bdf}: GSP-RM up ${u.ms} ms after booter load, result 0`);
      else {
        booted = false;
        report(ctx, "fail", `${g.bdf}: ${u ? `GSP-RM boot result 0x${u.result.toString(16)}` : 'no "GSP-RM up" line in the kernel log'}`);
      }
    }
    if (!booted) {
      say(ctx, "Driver lines: sudo dmesg | grep nvidia_rs | tail -60   (attach them to a bug report; then run rollback)");
      return false;
    }
    const init = readText("/sys/module/nvidia/initstate");
    report(ctx, init === "live" ? "ok" : "warn",
      `/sys/module/nvidia/initstate is ${init ?? "absent"}${init === "live" ? "" : ': NVML will report "GPU access blocked" (see Troubleshooting in docs/INSTALL.md)'}`);
  }

  heading(ctx, "nvidia-smi");
  const list = await exec(ctx, ["nvidia-smi", "-L"], { mutates: true, timeoutSec: 60 });
  if (list.timedOut) return stop(ctx, "nvidia-smi -L");
  if (list.code !== 0) {
    report(ctx, "fail", `nvidia-smi -L failed (exit ${list.code})`);
    return false;
  }
  const query = await exec(ctx, ["nvidia-smi", "--query-gpu=index,name,pci.bus_id,driver_version,memory.total,temperature.gpu", "--format=csv"],
    { mutates: true, timeoutSec: 60 });
  if (query.timedOut) return stop(ctx, "nvidia-smi --query-gpu");
  if (!(await healthy(ctx, baseline))) return false;

  heading(ctx, "CUDA smoke (optional)");
  let cudaSmoke: "pass" | "skipped" = "skipped";
  if (await confirm(ctx, "Run tools/vm/ga10x_cuda_smoke.py on each card (vector add, pinned copies, UVM, graphs, two processes)?")) {
    for (let i = 0; i < Math.max(bound.length, 1); i++) {
      const r = await exec(ctx, ["python3", join(ctx.repo, "tools/vm/ga10x_cuda_smoke.py")],
        { env: { CUDA_VISIBLE_DEVICES: String(i) }, mutates: true, timeoutSec: 300 });
      if (r.timedOut) return stop(ctx, `CUDA smoke on device ${i}`);
      if (r.code !== 0) {
        report(ctx, "fail", `CUDA smoke failed on device ${i} (exit ${r.code}); the card is not marked verified`);
        await healthy(ctx, baseline);
        return false;
      }
    }
    cudaSmoke = "pass";
    if (!(await healthy(ctx, baseline))) return false;
  }
  if (ctx.dryRun) return true;

  // Driver-side sensors, read from sysfs without going through NVML.
  for (const h of readdirSync("/sys/class/hwmon")) {
    const dir = join("/sys/class/hwmon", h);
    if (readText(join(dir, "name")) !== "nvdriver") continue;
    const milli = Number(readText(join(dir, "temp1_input")) ?? "NaN");
    report(ctx, "info", `hwmon ${h}: ${Number.isFinite(milli) ? `${Math.round(milli / 1000)} °C` : "no temperature reading"}`);
  }

  for (const g of bound) {
    state.verified[g.bdf] = { at: new Date().toISOString(), kernel: kernelRelease(), commit: gitHead(ctx.repo), cudaSmoke };
  }
  saveState(ctx, state);
  report(ctx, "ok", `verified: ${bound.map((g) => g.bdf).join(", ")} (CUDA smoke: ${cudaSmoke})`);
  const left = eligibleGpus().filter((g) => !state.verified[g.bdf]);
  if (left.length > 0) say(ctx, `\nNext: run "trial" again and choose all cards (${left.map((g) => gpuLabel(g)).join(", ")} not verified yet).`);
  else if (state.active?.mode === "trial") say(ctx, '\nAll cards verified. A reboot returns them to the stock driver; "persist" keeps nvidia_rs across boots.');
  return true;
}
