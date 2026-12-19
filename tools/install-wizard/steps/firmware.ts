// `firmware`: stage what the default GB20x boot path requests and install.sh does not fetch:
// the 580 GSP-RM image, and the GB20x bootloader and FMC, all from NVIDIA's own package.
import { createHash } from "node:crypto";
import { createReadStream, existsSync, mkdirSync, renameSync, rmSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { pipeline } from "node:stream/promises";
import { findFirmware, pins } from "../lib/facts.ts";
import { BOOT_DIR, BOOT_FILES, GSP_IMAGE, runFileName, runUrl, type Pins } from "../lib/plan.ts";
import { confirm, exec, heading, report, say, type Ctx } from "../lib/run.ts";

async function sha256(path: string): Promise<string> {
  const h = createHash("sha256");
  await pipeline(createReadStream(path), h);
  return h.digest("hex");
}

function layout(ctx: Ctx, p: Pins) {
  const dir = join(ctx.work, `nvidia-${p.version}`);
  return { dir, run: join(dir, runFileName(p.version)), pkg: join(dir, "pkg"), out: join(dir, "fw") };
}

export type FirmwareState = {
  /** Name the driver requests, relative to a firmware root. */
  rel: string;
  /** Reference copy from NVIDIA's package, once the firmware step has staged it. */
  src: string;
  /** Installed copy the kernel would load, or null. */
  at: string | null;
  state: "missing" | "same" | "differs" | "compressed" | "unverified";
};

/** Installed firmware against the staged reference. "unverified": present, but nothing staged to compare with. */
export async function firmwareStates(ctx: Ctx): Promise<FirmwareState[]> {
  const p = pins(ctx);
  const { pkg, out } = layout(ctx, p);
  const wanted: Array<[string, string]> = [
    [join(pkg, "firmware", GSP_IMAGE), `nvidia/${p.version}/${GSP_IMAGE}`],
    ...BOOT_FILES.map((f): [string, string] => [join(out, "gb202/gsp", f), `${BOOT_DIR}/${f}`]),
  ];
  const states: FirmwareState[] = [];
  for (const [src, rel] of wanted) {
    const at = findFirmware(rel);
    let state: FirmwareState["state"];
    if (at === null) state = "missing";
    else if (/\.(zst|xz)$/.test(at)) state = "compressed";
    else if (!existsSync(src)) state = "unverified";
    else state = (await sha256(at)) === (await sha256(src)) ? "same" : "differs";
    states.push({ rel, src, at, state });
  }
  return states;
}

export async function firmware(ctx: Ctx, stageOnly: boolean): Promise<boolean> {
  const p = pins(ctx);
  const { dir, run, pkg, out } = layout(ctx, p);
  heading(ctx, `Firmware from NVIDIA ${p.version} (kept under ${dir})`);
  mkdirSync(dir, { recursive: true });

  if (!existsSync(run) || (await sha256(run)) !== p.runSha256) {
    if (existsSync(run)) {
      report(ctx, "fail", `${run} does not match the pinned SHA-256; remove it and run this step again`);
      return false;
    }
    say(ctx, "Downloading NVIDIA's installer (about 400 MB). It is unpacked, never run as an installer.");
    const d = await exec(ctx, ["curl", "-fL", "--proto", "=https", "--retry", "3", "-C", "-", "-o", `${run}.part`, runUrl(p.version)], { mutates: true });
    if (d.skipped) {
      say(ctx, "[dry-run] then: verify its SHA-256, unpack it, extract the GB20x boot files, compare with /lib/firmware, install what is missing");
      return true;
    }
    if (d.code !== 0) return false;
    if ((await sha256(`${run}.part`)) !== p.runSha256) {
      report(ctx, "fail", `download does not match the pinned SHA-256 ${p.runSha256}; left as ${run}.part`);
      return false;
    }
    renameSync(`${run}.part`, run);
  }
  report(ctx, "ok", `${runFileName(p.version)} matches the SHA-256 pinned in tools/ada_single_gpu_trial.sh`);

  const rmObject = join(pkg, "kernel-open/nvidia/nv-kernel.o_binary");
  const gsp = join(pkg, "firmware", GSP_IMAGE);
  if (!existsSync(join(pkg, ".extracted")) || !existsSync(rmObject) || !existsSync(gsp)) {
    rmSync(pkg, { recursive: true, force: true });
    const x = await exec(ctx, ["sh", run, "--extract-only", "--target", pkg], { mutates: false });
    if (x.code !== 0) return false;
    writeFileSync(join(pkg, ".extracted"), "");
  }
  if ((await sha256(gsp)) !== p.gspSha256) {
    report(ctx, "fail", `${gsp} does not match its pinned SHA-256`);
    return false;
  }
  rmSync(out, { recursive: true, force: true });
  const e = await exec(ctx, ["python3", "-I", join(ctx.repo, "tools/extract_gsp_boot_ucode.py"),
    "--rm-object", rmObject, "--chip", "gb202", "--out-dir", out], { mutates: false });
  if (e.code !== 0) return false;

  // Commands still to run, in order. A stray copy is renamed, never overwritten or deleted.
  const todo: string[][] = [];
  for (const f of await firmwareStates(ctx)) {
    if (f.state === "same") report(ctx, "ok", `${f.rel}: installed copy is byte-identical to NVIDIA's (${f.at})`);
    else if (f.state === "compressed") report(ctx, "warn", `${f.rel}: a compressed copy exists at ${f.at}; left alone, not compared`);
    else if (f.state === "missing") {
      report(ctx, "info", `${f.rel}: not installed yet`);
      todo.push(["sudo", "install", "-D", "-m", "0644", f.src, join("/lib/firmware", f.rel)]);
    } else {
      report(ctx, "warn", `${f.rel}: ${f.at} is NOT the file from NVIDIA's ${p.version} package (different content)`);
      // --backup=numbered renames the stray copy to <name>.~N~ in the same step and never reuses a backup name.
      todo.push(["sudo", "install", "--backup=numbered", "-m", "0644", f.src, f.at!]);
    }
  }
  if (todo.length === 0) {
    report(ctx, "ok", "all three firmware files are in place");
    return true;
  }
  if (stageOnly) {
    say(ctx, "\n--stage-only: nothing installed. Without it, this step asks first and then runs:");
    for (const c of todo) say(ctx, `  ${c.join(" ")}`);
    return true;
  }
  say(ctx, "\nTo run:");
  for (const c of todo) say(ctx, `  ${c.join(" ")}`);
  if (!(await confirm(ctx, "Run these with sudo? A stray copy is kept beside the new file as <name>.~1~, not deleted."))) return false;
  for (const c of todo) {
    const r = await exec(ctx, c, { mutates: true });
    if (r.code !== 0) return false;
  }
  const bad = (await firmwareStates(ctx)).filter((f) => f.state !== "same" && f.state !== "compressed");
  if (bad.length > 0 && !ctx.dryRun) {
    report(ctx, "fail", `still not in place: ${bad.map((f) => f.rel).join(", ")}`);
    return false;
  }
  report(ctx, "ok", "firmware installed");
  say(ctx, `The unpacked package stays in ${pkg}: it also holds the ${p.version} userspace (nvidia-smi, libcuda) as a fallback, see the guide.`);
  return true;
}
