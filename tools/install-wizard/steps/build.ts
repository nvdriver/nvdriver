// `build`: make modules, without touching the running system.
import { join } from "node:path";
import { kernelRelease, rootOwnedCount } from "../lib/facts.ts";
import { capture, confirm, exec, heading, report, say, type Ctx } from "../lib/run.ts";

export async function build(ctx: Ctx): Promise<boolean> {
  heading(ctx, "Build nvidia_rs.ko (nothing is installed or loaded)");
  if (rootOwnedCount(ctx.repo) > 0) {
    report(ctx, "warn", "root-owned files in the checkout would make the build fail");
    if (!(await confirm(ctx, "Give the checkout back to your user with sudo chown?"))) return false;
    const user = capture(["id", "-un"]).stdout.trim();
    const group = capture(["id", "-gn"]).stdout.trim();
    const r = await exec(ctx, ["sudo", "chown", "-R", `${user}:${group}`, ctx.repo], { mutates: true });
    if (r.code !== 0) return false;
  }
  const r = await exec(ctx, ["make", "modules"], { mutates: true });
  if (r.skipped) return true;
  if (r.code !== 0) {
    report(ctx, "fail", `make modules failed (exit ${r.code}); the full output is in ${ctx.logFile}`);
    return false;
  }
  const vm = capture(["modinfo", "-F", "vermagic", join(ctx.repo, "kernel-open/nvidia_rs.ko")]).stdout.split(" ")[0];
  if (vm !== kernelRelease()) {
    report(ctx, "fail", `nvidia_rs.ko is built for "${vm}", the running kernel is ${kernelRelease()}`);
    return false;
  }
  report(ctx, "ok", `kernel-open/nvidia_rs.ko built for ${vm}; tools/check_kernel_module.py passed as part of the build`);
  say(ctx, "Optional: sh tools/validate_all.sh --offline   (the full offline gate; keep --offline, without it the last step loads the module on this host)");
  return true;
}
