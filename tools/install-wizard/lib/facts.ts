// Read-only facts about this machine. Nothing here opens a GPU device node or needs root.
import { spawnSync } from "node:child_process";
import { existsSync, lstatSync, readFileSync, readdirSync, readlinkSync } from "node:fs";
import { release } from "node:os";
import { basename, join } from "node:path";
import { setTimeout as sleep } from "node:timers/promises";
import {
  KNOWN_GPUS, parsePacmanModified, parsePins, parsePs, stillStuck, versionFromSoname, wedgeCandidates,
  type KnownGpu, type Pins, type Task,
} from "./plan.ts";
import { capture, type Ctx } from "./run.ts";

export function readText(path: string): string | null {
  try {
    return readFileSync(path, "utf8").trim();
  } catch {
    return null;
  }
}

function list(dir: string): string[] {
  try {
    return readdirSync(dir);
  } catch {
    return [];
  }
}

export type Gpu = {
  bdf: string;
  deviceId: string;
  driver: string | null;
  bootVga: boolean;
  /** Connectors with a monitor attached, e.g. "card2-DP-1". */
  connected: string[];
  /** /dev/dri nodes of this card. */
  drmNodes: string[];
  known: KnownGpu | undefined;
};

export function gpuLabel(g: Gpu): string {
  return g.known ? `${g.known.name} (${g.known.die})` : `NVIDIA device 10de:${g.deviceId.slice(2)}`;
}

const PCI = "/sys/bus/pci/devices";

function pciDisplayDevices(): Array<{ bdf: string; vendor: string }> {
  return list(PCI)
    .filter((bdf) => (readText(join(PCI, bdf, "class")) ?? "").startsWith("0x03"))
    .map((bdf) => ({ bdf, vendor: readText(join(PCI, bdf, "vendor")) ?? "" }));
}

export function nvidiaGpus(): Gpu[] {
  return pciDisplayDevices().filter((d) => d.vendor === "0x10de").map(({ bdf }) => {
    const dev = join(PCI, bdf);
    const deviceId = readText(join(dev, "device")) ?? "0x0000";
    let driver: string | null = null;
    try {
      driver = basename(readlinkSync(join(dev, "driver")));
    } catch { /* no driver bound */ }
    const cards = list(join(dev, "drm"));
    const connected = cards.filter((c) => /^card\d+$/.test(c)).flatMap((card) =>
      list(join(dev, "drm", card))
        .filter((c) => c.startsWith(`${card}-`) && readText(join(dev, "drm", card, c, "status")) === "connected"));
    return {
      bdf, deviceId, driver, connected,
      bootVga: readText(join(dev, "boot_vga")) === "1",
      drmNodes: cards.filter((c) => /^(card|renderD)\d+$/.test(c)).map((c) => `/dev/dri/${c}`),
      known: KNOWN_GPUS[deviceId],
    };
  });
}

/** GPUs this wizard handles: known GB20x models with no monitor and no firmware console on them. */
export function eligibleGpus(): Gpu[] {
  return nvidiaGpus().filter((g) => g.known && g.connected.length === 0 && !g.bootVga);
}

/** NVIDIA package version and digests, from the one place the repository pins them. */
export function pins(ctx: Ctx): Pins {
  return parsePins(readText(join(ctx.repo, "tools/ada_single_gpu_trial.sh")) ?? "");
}

/** Display-class PCI devices from another vendor: the cards that keep the console and desktop. */
export function otherDisplayGpus(): string[] {
  return pciDisplayDevices().filter((d) => d.vendor !== "0x10de").map((d) => d.bdf);
}

export const kernelRelease = release;

export function taint(): number {
  return Number(readText("/proc/sys/kernel/tainted") ?? "0");
}

function sampleTasks(): Task[] {
  return parsePs(capture(["ps", "-eLo", "pid=,tid=,stat=,wchan:40=,comm="]).stdout);
}

/**
 * Driver tasks stuck in uninterruptible sleep. One sample is not evidence (see
 * docs/RUNTIME_KTHREAD_STATES.md), so candidates are sampled again after `graceSec`.
 */
export async function stuckTasks(graceSec = 20): Promise<Task[]> {
  const first = sampleTasks();
  if (wedgeCandidates(first).length === 0) return [];
  await sleep(graceSec * 1000);
  return stillStuck(first, sampleTasks());
}

/** A real module directory. nvidia_rs presents /sys/module/nvidia as a symlink to itself. */
export function stockLoaded(): boolean {
  try {
    return lstatSync("/sys/module/nvidia").isDirectory();
  } catch {
    return false;
  }
}

export function moduleLoaded(name: string): boolean {
  return existsSync(`/sys/module/${name}`);
}

/** Where the kernel's firmware loader looks, most specific first. */
function firmwareRoots(): string[] {
  const rel = kernelRelease();
  const custom = readText("/sys/module/firmware_class/parameters/path");
  return [
    ...(custom ? [custom] : []),
    `/lib/firmware/updates/${rel}`, "/lib/firmware/updates", `/lib/firmware/${rel}`, "/lib/firmware",
  ];
}

/** Path of an installed firmware file (plain, .zst or .xz), or null. */
export function findFirmware(relative: string): string | null {
  for (const root of firmwareRoots()) {
    for (const suffix of ["", ".zst", ".xz"]) {
      const p = join(root, relative + suffix);
      if (existsSync(p)) return p;
    }
  }
  return null;
}

export type Userspace = {
  /** What libcuda.so.1 points at, e.g. "libcuda.so.620.85.02". */
  target: string;
  /** Null when the target is not a plain libcuda.so.<version> name. */
  version: string | null;
  /** nvidia-utils files whose content no longer matches the package (pacman hosts only). */
  modified: string[];
};

/** The installed NVIDIA userspace as libcuda.so.1 resolves, or null without one. */
export function userspace(): Userspace | null {
  for (const dir of ["/usr/lib", "/usr/lib64", "/usr/lib/x86_64-linux-gnu"]) {
    let target: string;
    try {
      target = basename(readlinkSync(join(dir, "libcuda.so.1")));
    } catch {
      continue;
    }
    const check = spawnSync("pacman", ["-Qkk", "nvidia-utils"], { encoding: "utf8", env: { ...process.env, LC_ALL: "C" } });
    const modified = parsePacmanModified(`${check.stdout ?? ""}${check.stderr ?? ""}`);
    return { target, version: versionFromSoname(target), modified };
  }
  return null;
}

/**
 * Processes with a /dev/nvidia* descriptor that this user may inspect. Other users' processes are
 * invisible here; `sudo fuser` in the trial step is the complete check.
 */
export function visibleGpuClients(): Array<{ pid: number; comm: string }> {
  const out: Array<{ pid: number; comm: string }> = [];
  for (const pid of list("/proc").filter((p) => /^\d+$/.test(p))) {
    const fds = list(`/proc/${pid}/fd`);
    const holds = fds.some((fd) => {
      try {
        return readlinkSync(`/proc/${pid}/fd/${fd}`).startsWith("/dev/nvidia");
      } catch {
        return false;
      }
    });
    if (holds) out.push({ pid: Number(pid), comm: readText(`/proc/${pid}/comm`) ?? "?" });
  }
  return out;
}

export function unitActive(unit: string): boolean {
  return capture(["systemctl", "is-active", "--quiet", unit]).code === 0;
}

/** Number of root-owned entries in the checkout; they make an unprivileged build fail. */
export function rootOwnedCount(repo: string): number {
  const r = capture(["find", repo, "-xdev", "-user", "root", "-printf", "x"], { timeoutMs: 120_000 });
  return r.stdout.length;
}

export function gitHead(repo: string): string {
  return capture(["git", "-C", repo, "rev-parse", "--short", "HEAD"]).stdout.trim() || "unknown";
}

/** Device nodes nvidia_rs creates, one per bound GPU. */
export function rmapiGpuNodes(): string[] {
  return list("/dev").filter((n) => /^nvidia-rs-rmapi-gpu\d+$/.test(n)).sort().map((n) => `/dev/${n}`);
}
