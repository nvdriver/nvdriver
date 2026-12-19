// Pure logic: no file, process or device access here, so it can be unit-tested as is.

export type KnownGpu = {
  name: string;
  die: string;
  /** Lower runs first: the card with the most bare-metal evidence on master goes first. */
  trialOrder: number;
  /** What docs/50-series-notes.md records for this model. Not a parity claim. */
  evidence: string;
};

/** GB20x models docs/50-series-notes.md has silicon reports for, by PCI device id. */
export const KNOWN_GPUS: Record<string, KnownGpu> = {
  "0x2d04": {
    name: "GeForce RTX 5060 Ti", die: "GB206", trialOrder: 1,
    evidence: "bare metal on master: GSP-RM 580 boot, CUDA smoke, PyTorch and llama.cpp under 620.85.02 userspace",
  },
  "0x2d05": {
    name: "GeForce RTX 5060", die: "GB206", trialOrder: 2,
    evidence: "bare metal on master: GSP-RM 580 boot, nvidia-smi, CUDA smoke",
  },
  "0x2c05": {
    name: "GeForce RTX 5070 Ti", die: "GB203", trialOrder: 3,
    evidence: "bare metal: GSP-RM 580 boot, nvidia-smi, CUDA context and 1 MiB alloc; CUDA smoke only in a VFIO guest",
  },
  "0x2f04": {
    name: "GeForce RTX 5070", die: "GB205", trialOrder: 4,
    evidence: "VFIO guest only: CUDA smoke and Vulkan with open PRs stacked",
  },
  "0x2c02": {
    name: "GeForce RTX 5080", die: "GB203", trialOrder: 5,
    evidence: "bare metal: CUDA smoke only with PR #991 stacked",
  },
};

/** Files the default ga10x_gsp=1 path requests on GB20x, relative to a firmware root. */
export const GSP_IMAGE = "gsp_ga10x.bin";
export const BOOT_FILES = ["bootloader-580.bin", "fmc-580.bin"] as const;
export const BOOT_DIR = "nvidia/gb202/gsp";

export function requiredFirmware(version: string): string[] {
  return [`nvidia/${version}/${GSP_IMAGE}`, ...BOOT_FILES.map((f) => `${BOOT_DIR}/${f}`)];
}

export function isBdf(s: string): boolean {
  return /^[0-9a-f]{4}:[0-9a-f]{2}:[0-9a-f]{2}\.[0-7]$/.test(s);
}

export type Mode = "trial" | "persist";

/**
 * Environment for ./install.sh on a compute-only RTX 50 host.
 *   BUILD_BRIDGES=0      the bridges are for stock nvidia-uvm.ko/nvidia-modeset.ko; built-in UVM is used
 *   LOAD_DESKTOP_KMS=0   no display hangs off these cards, so nvidia_rs_drm/modeset stay out
 *   AUTO_TUNE=0          nvdriver-tune only calibrates Volta (GV100) cards; keep it out of the picture
 *   EXTRACT_FIRMWARE=0   install.sh only knows the pre-GSP and Ada sets; `firmware` staged GB20x
 */
export function installEnv(mode: Mode, bdfs: string[]): Record<string, string> {
  if (bdfs.length === 0) throw new Error("no GPU selected");
  for (const b of bdfs) if (!isBdf(b)) throw new Error(`not a PCI address: ${b}`);
  return {
    AUTOLOAD: mode === "persist" ? "1" : "0",
    BUILD_BRIDGES: "0",
    LOAD_DESKTOP_KMS: "0",
    AUTO_TUNE: "0",
    EXTRACT_FIRMWARE: "0",
    MODPROBE_ARGS: `runtime_engines=1 pci_target=${bdfs.join(",")}`,
  };
}

export function shq(s: string): string {
  return /^[A-Za-z0-9_@%+=:,./-]+$/.test(s) ? s : `'${s.replaceAll("'", `'\\''`)}'`;
}

export function renderCommand(argv: string[], env: Record<string, string> = {}): string {
  const pre = Object.entries(env).map(([k, v]) => `${k}=${shq(v)}`);
  return [...pre, ...argv.map(shq)].join(" ");
}

export type Pins = { version: string; runSha256: string; gspSha256: string };

/**
 * The NVIDIA package version and digests are pinned once, in tools/ada_single_gpu_trial.sh.
 * Read them from there instead of keeping a second copy that could drift.
 */
export function parsePins(script: string): Pins {
  const grab = (name: string, re: string): string => {
    const m = new RegExp(`^${name}=(${re})\\s*$`, "m").exec(script);
    if (!m) throw new Error(`${name} not found in tools/ada_single_gpu_trial.sh`);
    return m[1];
  };
  return {
    version: grab("NV_VER", "[0-9]+\\.[0-9]+(?:\\.[0-9]+)?"),
    runSha256: grab("RUN_SHA256", "[0-9a-f]{64}"),
    gspSha256: grab("GSP_FW_SHA256", "[0-9a-f]{64}"),
  };
}

export function runFileName(version: string): string {
  return `NVIDIA-Linux-x86_64-${version}.run`;
}

export function runUrl(version: string): string {
  return `https://download.nvidia.com/XFree86/Linux-x86_64/${version}/${runFileName(version)}`;
}

/** libcuda.so.620.85.02 -> 620.85.02 */
export function versionFromSoname(name: string): string | null {
  const m = /\.so\.([0-9]+\.[0-9]+(?:\.[0-9]+)?)$/.exec(name);
  return m ? m[1] : null;
}

/** Files `pacman -Qkk <package>` (run with LC_ALL=C) reports with a content mismatch. */
export function parsePacmanModified(output: string): string[] {
  return [...output.matchAll(/^warning: \S+: (\S+) \(SHA256 checksum mismatch\)$/gm)].map((m) => m[1]);
}

// Kernel taint bits (Documentation/admin-guide/tainted-kernels.rst).
const TAINT_FLAGS: Array<[number, string, string]> = [
  [0, "P", "proprietary module"], [4, "M", "machine check"], [7, "D", "kernel oops (died)"],
  [9, "W", "kernel warning"], [12, "O", "out-of-tree module"], [13, "E", "unsigned module"],
  [14, "L", "soft lockup"],
];
/** Bits that mean "stop GPU work": machine check, oops, soft lockup. A warning (W) is reported, not fatal. */
const FATAL_TAINT = (1 << 4) | (1 << 7) | (1 << 14);

export function decodeTaint(value: number): string[] {
  return TAINT_FLAGS.filter(([bit]) => (value & (1 << bit)) !== 0).map(([, c, d]) => `${c} (${d})`);
}

/** Fatal bits set now that were not set in the baseline. */
export function newFatalTaint(baseline: number, now: number): number {
  return now & ~baseline & FATAL_TAINT;
}

export function fatalTaint(value: number): number {
  return value & FATAL_TAINT;
}

export type Task = { pid: number; tid: number; stat: string; wchan: string; comm: string };

/** Parses `ps -eLo pid=,tid=,stat=,wchan:40=,comm=`. */
export function parsePs(text: string): Task[] {
  const out: Task[] = [];
  for (const line of text.split("\n")) {
    const m = /^\s*(\d+)\s+(\d+)\s+(\S+)\s+(\S+)\s+(.+?)\s*$/.exec(line);
    if (m) out.push({ pid: +m[1], tid: +m[2], stat: m[3], wchan: m[4], comm: m[5] });
  }
  return out;
}

const DRIVER_TASK = /nvidia|^nv_|^modprobe$|^insmod$|^rmmod$/;
/** Wait channels inside the driver: catches a kworker or a user program (python3, llama) stuck there. */
const DRIVER_WCHAN = /^(nv_|nvidia|uvm_)/;

/**
 * Uninterruptible driver-related tasks that are candidates for "wedged", following
 * docs/RUNTIME_KTHREAD_STATES.md: a parked nvidia_rs_rt* thread is not one (exempt only while it
 * waits in nv_rs_runtime_park_wait), and one sample proves nothing, so callers must sample twice
 * and keep only tasks reported by stillStuck().
 */
export function wedgeCandidates(tasks: Task[]): Task[] {
  return tasks.filter((t) =>
    t.stat.startsWith("D") && (DRIVER_TASK.test(t.comm) || DRIVER_WCHAN.test(t.wchan)) &&
    !(t.comm.startsWith("nvidia_rs_rt") && t.wchan === "nv_rs_runtime_park_wait"));
}

/** Candidates present in both samples, in the same wait channel. */
export function stillStuck(first: Task[], second: Task[]): Task[] {
  const before = new Map(wedgeCandidates(first).map((t) => [t.tid, t.wchan]));
  return wedgeCandidates(second).filter((t) => before.get(t.tid) === t.wchan);
}

export type GspUp = { bdf: string; ms: number; result: number };

/** Last "GSP-RM up" line per GPU: `nvidia_rs <bdf>: ga10x: GSP-RM up: ms after booter-load, result 50b 0 0 0`. */
export function parseGspUp(dmesg: string): Map<string, GspUp> {
  const out = new Map<string, GspUp>();
  const re = /nvidia_rs (\S+): ga10x: GSP-RM up:.*result ([0-9a-f]+) ([0-9a-f]+)/g;
  for (const m of dmesg.matchAll(re)) {
    out.set(m[1], { bdf: m[1], ms: parseInt(m[2], 16), result: parseInt(m[3], 16) });
  }
  return out;
}

/** True when /etc/modprobe.d/nvdriver.conf carries the AUTOLOAD=1 stock blacklist. */
export function hasStockBlacklist(modprobeConf: string): boolean {
  // modprobe reads "-" and "_" alike, so nvidia-drm must not pass for nvidia any more than nvidia_drm does.
  return /^\s*(blacklist\s+nvidia(?![\w-])|install\s+nvidia\s)/m.test(modprobeConf);
}

export type TrialChoice = { label: string; bdfs: string[] };

/**
 * Trial menus, recommended choice first: the best-validated card alone while nothing has passed
 * `verify` on this host, then all cards together.
 */
export function trialChoices(
  gpus: Array<{ bdf: string; label: string; trialOrder: number }>,
  verified: string[],
): TrialChoice[] {
  const sorted = [...gpus].sort((a, b) => a.trialOrder - b.trialOrder);
  const single = sorted.map((g) => ({ label: `${g.label} only (${g.bdf})`, bdfs: [g.bdf] }));
  if (sorted.length < 2) return single;
  const all = { label: `all ${sorted.length} cards`, bdfs: sorted.map((g) => g.bdf) };
  if (sorted.some((g) => verified.includes(g.bdf))) return [all, ...single];
  return [single[0], all, ...single.slice(1)];
}
