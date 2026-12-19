// `rollback`: ./uninstall.sh, then back to the stock driver.
import { healthy, waitForNoClients } from "../lib/checks.ts";
import { moduleLoaded, nvidiaGpus, readText, stockLoaded } from "../lib/facts.ts";
import { hasStockBlacklist } from "../lib/plan.ts";
import { choose, confirm, exec, have, heading, report, say, type Ctx } from "../lib/run.ts";
import { loadState, saveState } from "../lib/state.ts";

export async function rollback(ctx: Ctx): Promise<boolean> {
  heading(ctx, "Rollback to the stock driver");
  const state = loadState(ctx);
  const blacklisted = hasStockBlacklist(readText("/etc/modprobe.d/nvdriver.conf") ?? "");
  // Unloading a driver that already has a stuck task would only add another one.
  if (!(await healthy(ctx, state.active?.baselineTaint))) return false;
  if (!(await waitForNoClients(ctx, nvidiaGpus()))) return false;
  if (!(await confirm(ctx, "Run ./uninstall.sh (unloads nvidia_rs, removes its modules and the configuration install.sh wrote)?"))) return false;
  const u = await exec(ctx, ["./uninstall.sh"], { mutates: true });
  if (u.code !== 0) {
    report(ctx, "fail", `uninstall.sh stopped with exit ${u.code}; read its last lines above`);
    return false;
  }
  if (blacklisted) {
    say(ctx, "This was an AUTOLOAD=1 install: the initramfs may still carry the stock blacklist.");
    if (have("mkinitcpio") && (await confirm(ctx, "Rebuild the initramfs now (sudo mkinitcpio -P)?"))) {
      await exec(ctx, ["sudo", "mkinitcpio", "-P"], { mutates: true });
    } else say(ctx, "Rebuild the initramfs before rebooting, or stock nvidia stays blacklisted at boot.");
  }
  const owed = state.active?.stoppedPersistenced ?? false;
  state.active = undefined;
  saveState(ctx, state);

  if (!ctx.dryRun && moduleLoaded("nvidia_rs")) {
    report(ctx, "warn", "nvidia_rs is still loaded (uninstall.sh says why above). Reboot to finish; the stock driver loads on that boot.");
    return true;
  }
  const pick = await choose(ctx, "How do you want the stock driver back?", [
    "Reboot when it suits you (stock nvidia initializes the cards from a cold state)",
    "Load stock nvidia now, without a reboot (sudo modprobe nvidia)",
  ]);
  if (pick === 0) {
    say(ctx, "Reboot yourself when ready; the wizard never does. Until then the NVIDIA cards have no driver.");
    return true;
  }
  const m = await exec(ctx, ["sudo", "modprobe", "nvidia"], { mutates: true, timeoutSec: 120 });
  if (m.code !== 0) {
    report(ctx, "fail", "modprobe nvidia failed or timed out; reboot to get the stock driver back");
    return false;
  }
  const smi = await exec(ctx, ["nvidia-smi", "-L"], { mutates: true, timeoutSec: 60 });
  if (smi.code !== 0) {
    report(ctx, "fail", "the stock driver did not answer nvidia-smi; do not retry, reboot instead");
    return false;
  }
  if (owed && (ctx.dryRun || stockLoaded())) await exec(ctx, ["sudo", "systemctl", "start", "nvidia-persistenced"], { mutates: true });
  report(ctx, "ok", "stock driver is back; restart the GPU programs you stopped");
  return await healthy(ctx);
}
