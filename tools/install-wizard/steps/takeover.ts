// `trial` and `persist`: hand the selected cards to nvidia_rs through ./install.sh.
// The wizard prepares and checks; the replacement itself is install.sh's job, unchanged.
import { healthy, waitForNoClients } from "../lib/checks.ts";
import {
  eligibleGpus, gitHead, gpuLabel, kernelRelease, nvidiaGpus, rootOwnedCount, stockLoaded, taint, unitActive,
} from "../lib/facts.ts";
import { installEnv, renderCommand, trialChoices, type Mode } from "../lib/plan.ts";
import { choose, confirm, exec, have, heading, report, say, type Ctx } from "../lib/run.ts";
import { loadState, saveState } from "../lib/state.ts";
import { firmwareStates } from "./firmware.ts";

export async function takeover(ctx: Ctx, mode: Mode): Promise<boolean> {
  heading(ctx, mode === "trial" ? "Trial: nvidia_rs for this boot only" : "Persist: nvidia_rs at every boot");
  const state = loadState(ctx);
  const all = nvidiaGpus();
  const gpus = eligibleGpus();

  // A missing prerequisite ends the step, except under --dry-run, where the rest is still worth showing.
  const blocked = (text: string): boolean => {
    report(ctx, "fail", text);
    if (ctx.dryRun) say(ctx, "[dry-run] going on to show the remaining steps");
    return !ctx.dryRun;
  };
  // install.sh unloads the stock driver for every NVIDIA card, so one card with a monitor is enough to refuse.
  const withDisplay = all.filter((g) => g.connected.length > 0 || g.bootVga);
  if (withDisplay.length > 0) {
    report(ctx, "fail", `a display hangs off ${withDisplay.map((g) => g.bdf).join(", ")}; this wizard only handles compute-only cards (see docs/INSTALL.md)`);
    return false;
  }
  if (gpus.length === 0) {
    report(ctx, "fail", "no RTX 50 card this wizard knows was found");
    return false;
  }
  const fw = await firmwareStates(ctx);
  const lacking = fw.filter((f) => f.state === "missing" || f.state === "differs");
  if (lacking.length > 0 && blocked(`firmware missing or not NVIDIA's (${lacking.map((f) => f.rel).join(", ")}): run the "firmware" step first`)) return false;
  for (const f of fw.filter((x) => x.state === "unverified" || x.state === "compressed")) {
    report(ctx, "warn", `${f.at} was not compared with NVIDIA's package; the "firmware" step does that`);
  }
  if (rootOwnedCount(ctx.repo) > 0 && blocked('root-owned files in the checkout: run the "build" step first, it offers the fix')) return false;
  if (!(await healthy(ctx, state.active?.baselineTaint))) return false;

  let targets: string[];
  if (mode === "trial") {
    const choices = trialChoices(
      gpus.map((g) => ({ bdf: g.bdf, label: gpuLabel(g), trialOrder: g.known!.trialOrder })),
      Object.keys(state.verified),
    );
    targets = choices[await choose(ctx, "Which card(s) should nvidia_rs take?", choices.map((c) => c.label))].bdfs;
  } else {
    targets = gpus.map((g) => g.bdf);
    const unproven = targets.filter((b) => state.verified[b]?.kernel !== kernelRelease());
    if (unproven.length > 0 &&
        blocked(`not verified on this kernel yet: ${unproven.join(", ")}. Run "trial" with all cards, then "verify", before making it permanent.`)) return false;
  }
  const idle = all.filter((g) => !targets.includes(g.bdf));
  const env = installEnv(mode, targets);
  const command = renderCommand(["./install.sh"], env);

  say(ctx, "\nWhat happens next:");
  say(ctx, "  - nvidia-persistenced is stopped, and every program using the GPUs has to be stopped by you");
  say(ctx, "  - install.sh rebuilds, unloads the stock nvidia modules for ALL NVIDIA cards, installs nvidia_rs under");
  say(ctx, `    /lib/modules/${kernelRelease()}/updates/nvdriver, writes /etc/modprobe.d/nvdriver.conf, a udev rule and a`);
  say(ctx, "    systemd unit, then loads nvidia_rs");
  say(ctx, `  - nvidia_rs binds ${targets.join(" and ")}`);
  if (idle.length > 0) say(ctx, `  - ${idle.map((g) => `${g.bdf} (${gpuLabel(g)})`).join(", ")} stays without a driver until the trial ends`);
  if (mode === "trial") say(ctx, "  - nothing is blacklisted: a reboot gives all cards back to the stock driver");
  else say(ctx, "  - stock nvidia is blacklisted and nvidia_rs loads at every boot, until you run the rollback step");
  say(ctx, `\n  ${command}\n`);

  const sudo = await exec(ctx, ["sudo", "-v"], { mutates: true });
  if (sudo.code !== 0) return false;
  let stoppedPersistenced = state.active?.stoppedPersistenced ?? false;
  if (unitActive("nvidia-persistenced")) {
    // install.sh restarts the daemon if it finds it running, and that restart would be the first
    // open of the GPU, outside any timeout. Stopping it here leaves the first open to `verify`.
    if (!(await confirm(ctx, "Stop nvidia-persistenced now?"))) return false;
    const r = await exec(ctx, ["sudo", "systemctl", "stop", "nvidia-persistenced"], { mutates: true });
    if (r.code !== 0) return false;
    stoppedPersistenced = true;
  }
  if (!(await waitForNoClients(ctx, all))) return false;
  if (!(await confirm(ctx, `Run install.sh as shown above (${mode} mode)?`, mode))) {
    say(ctx, "Nothing was changed.");
    return false;
  }
  const baselineTaint = state.active?.baselineTaint ?? taint();
  state.active = {
    mode, targets, kernel: kernelRelease(), commit: gitHead(ctx.repo),
    startedAt: new Date().toISOString(), baselineTaint, stoppedPersistenced,
  };
  saveState(ctx, state);

  const r = await exec(ctx, ["./install.sh"], { env, mutates: true });
  if (r.code !== 0) {
    report(ctx, "fail", `install.sh stopped with exit ${r.code}. Read its last lines above; "rollback" removes what it wrote.`);
    return false;
  }
  if (!r.skipped) {
    const now = nvidiaGpus();
    const unbound = targets.filter((b) => now.find((g) => g.bdf === b)?.driver !== "nvidia_rs");
    if (stockLoaded() || unbound.length > 0) {
      report(ctx, "fail", `takeover incomplete: stock nvidia loaded=${stockLoaded()}, not bound to nvidia_rs: ${unbound.join(", ") || "none"}`);
      say(ctx, 'Something still held the stock driver. Run "rollback", stop the remaining GPU users, and try again.');
      return false;
    }
    report(ctx, "ok", `${targets.join(", ")} bound to nvidia_rs; no GPU has been opened yet`);
  }
  if (!(await healthy(ctx, baselineTaint))) return false;

  if (mode === "persist") {
    say(ctx, "\nThe blacklist only holds at boot once the initramfs carries it.");
    if (have("mkinitcpio")) {
      if (await confirm(ctx, "Rebuild the initramfs now (sudo mkinitcpio -P)?")) {
        const m = await exec(ctx, ["sudo", "mkinitcpio", "-P"], { mutates: true });
        if (m.code !== 0) return false;
      }
    } else say(ctx, "mkinitcpio not found: rebuild the initramfs with your distribution's tool before rebooting.");
    say(ctx, "After every kernel upgrade: boot the new kernel, then run this step again. The modules are not");
    say(ctx, "rebuilt automatically, and with the stock driver blacklisted the cards have no driver until you do.");
  }
  say(ctx, '\nNext: the "verify" step. It performs the first open of each card, under a timeout.');
  return true;
}
