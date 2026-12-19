import { test } from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { join } from "node:path";
import {
  KNOWN_GPUS, decodeTaint, fatalTaint, hasStockBlacklist, installEnv, isBdf, newFatalTaint, parseGspUp,
  parsePacmanModified,
  parsePins, parsePs, renderCommand, requiredFirmware, runFileName, runUrl, shq, stillStuck, trialChoices,
  versionFromSoname, wedgeCandidates,
} from "../lib/plan.ts";

test("isBdf", () => {
  assert.equal(isBdf("0000:05:00.0"), true);
  assert.equal(isBdf("0000:b3:00.7"), true);
  assert.equal(isBdf("000:05:00.0"), false); // domain needs four digits
  assert.equal(isBdf("00000:05:00.0"), false);
  assert.equal(isBdf("0000:B3:00.0"), false); // sysfs spells hex lowercase
  assert.equal(isBdf("0000:05:00.8"), false);
  assert.equal(isBdf("0000:05:00.0 "), false);
  assert.equal(isBdf("0000:05:00.0,0000:06:00.0"), false);
  assert.equal(isBdf(""), false);
});

test("installEnv: trial, one GPU", () => {
  assert.deepEqual(installEnv("trial", ["0000:05:00.0"]), {
    AUTOLOAD: "0", BUILD_BRIDGES: "0", LOAD_DESKTOP_KMS: "0", AUTO_TUNE: "0", EXTRACT_FIRMWARE: "0",
    MODPROBE_ARGS: "runtime_engines=1 pci_target=0000:05:00.0",
  });
});

test("installEnv: persist, two GPUs joined with a comma", () => {
  const env = installEnv("persist", ["0000:05:00.0", "0000:06:00.0"]);
  assert.equal(env.AUTOLOAD, "1");
  assert.equal(env.MODPROBE_ARGS, "runtime_engines=1 pci_target=0000:05:00.0,0000:06:00.0");
  for (const k of ["BUILD_BRIDGES", "LOAD_DESKTOP_KMS", "AUTO_TUNE", "EXTRACT_FIRMWARE"]) assert.equal(env[k], "0");
});

test("installEnv: rejects an empty list and a malformed address", () => {
  assert.throws(() => installEnv("trial", []), /no GPU selected/);
  assert.throws(() => installEnv("trial", ["0000:05:00.0", "05:00.0"]), /not a PCI address: 05:00\.0/);
});

test("shq and renderCommand", () => {
  assert.equal(shq("install.sh"), "install.sh");
  assert.equal(shq("./tools/x-y_z@1:2,3=4%+"), "./tools/x-y_z@1:2,3=4%+");
  assert.equal(shq("a b"), "'a b'");
  assert.equal(shq("it's"), `'it'\\''s'`);
  assert.equal(shq(""), "''");
  assert.equal(shq("$HOME"), "'$HOME'");
  assert.equal(
    renderCommand(["sudo", "-E", "./install.sh"], { AUTOLOAD: "0", MODPROBE_ARGS: "runtime_engines=1 pci_target=0000:05:00.0" }),
    "AUTOLOAD=0 MODPROBE_ARGS='runtime_engines=1 pci_target=0000:05:00.0' sudo -E ./install.sh",
  );
  assert.equal(renderCommand(["echo", "it's here"]), `echo 'it'\\''s here'`);
});

// Same shape as tools/ada_single_gpu_trial.sh lines 82-86.
const PIN_FIXTURE = `
NV_VER=580.178.04
RUN_NAME=NVIDIA-Linux-x86_64-$NV_VER.run
RUN_SHA256=${"a".repeat(64)}
GSP_FW_SHA256=${"0123456789abcdef".repeat(4)}
`;

test("parsePins: inline fixture", () => {
  assert.deepEqual(parsePins(PIN_FIXTURE), {
    version: "580.178.04", runSha256: "a".repeat(64), gspSha256: "0123456789abcdef".repeat(4),
  });
});

test("parsePins: the real trial script", () => {
  const script = readFileSync(join(import.meta.dirname, "..", "..", "ada_single_gpu_trial.sh"), "utf8");
  const pins = parsePins(script);
  assert.match(pins.version, /^\d+\.\d+(\.\d+)?$/);
  assert.match(pins.runSha256, /^[0-9a-f]{64}$/);
  assert.match(pins.gspSha256, /^[0-9a-f]{64}$/);
});

test("parsePins: missing or malformed pin throws", () => {
  assert.throws(() => parsePins(PIN_FIXTURE.replace(/^GSP_FW_SHA256=.*$/m, "")), /GSP_FW_SHA256 not found/);
  assert.throws(() => parsePins(PIN_FIXTURE.replace("a".repeat(64), "a".repeat(63))), /RUN_SHA256 not found/);
  assert.throws(() => parsePins(PIN_FIXTURE.replace("NV_VER=", "# NV_VER=")), /NV_VER not found/);
});

test("runFileName, runUrl, versionFromSoname, requiredFirmware", () => {
  assert.equal(runFileName("580.178.04"), "NVIDIA-Linux-x86_64-580.178.04.run");
  assert.equal(runUrl("580.178.04"),
    "https://download.nvidia.com/XFree86/Linux-x86_64/580.178.04/NVIDIA-Linux-x86_64-580.178.04.run");
  assert.equal(versionFromSoname("libcuda.so.620.85.02"), "620.85.02");
  assert.equal(versionFromSoname("/usr/lib/libnvidia-ml.so.580.178"), "580.178");
  assert.equal(versionFromSoname("libcuda.so.1"), null);
  assert.equal(versionFromSoname("libcuda.so"), null);
  assert.deepEqual(requiredFirmware("580.178.04"), [
    "nvidia/580.178.04/gsp_ga10x.bin", "nvidia/gb202/gsp/bootloader-580.bin", "nvidia/gb202/gsp/fmc-580.bin",
  ]);
});

test("taint: decode, fatal and new-fatal", () => {
  assert.deepEqual(decodeTaint(12288), ["O (out-of-tree module)", "E (unsigned module)"]);
  assert.deepEqual(decodeTaint(0), []);
  assert.equal(fatalTaint(12288), 0);
  assert.equal(newFatalTaint(12288, 12288 | 128), 128);
  assert.equal(newFatalTaint(12288, 12288 | 512), 0); // a warning is reported, not fatal
  assert.equal(fatalTaint(512), 0);
  assert.equal(newFatalTaint(12288 | 128, 12288 | 128), 0); // oops already in the baseline
  assert.equal(newFatalTaint(128, 128 | (1 << 14) | (1 << 4)), (1 << 14) | (1 << 4));
  assert.equal(fatalTaint(128 | 512 | 12288), 128);
});

// `ps -eLo pid=,tid=,stat=,wchan:40=,comm=`: pid tid stat wchan comm (comm may hold spaces or slashes).
const PS_A = `
  1201   1201 D    nv_rs_runtime_park_wait   nvidia_rs_rt0
  1202   1202 D    nv_rs_gsp_rpc_wait        nvidia_rs_rt1
    88     88 D    io_schedule               kworker/3:1
  1300   1300 S    do_sys_poll               nvidia-persistenced
  1400   1401 D    nv_open_q_wait            nv_open_q
  1500   1500 Dl   nv_rs_gsp_rpc_wait        python3 main.py
  1600   1600 D+   uvm_wait                  nvidia-smi
`;

test("parsePs", () => {
  const tasks = parsePs(PS_A);
  assert.equal(tasks.length, 7);
  assert.deepEqual(tasks[0], { pid: 1201, tid: 1201, stat: "D", wchan: "nv_rs_runtime_park_wait", comm: "nvidia_rs_rt0" });
  assert.equal(tasks[2].comm, "kworker/3:1");
  assert.equal(tasks[5].comm, "python3 main.py");
  assert.deepEqual(parsePs(""), []);
});

test("wedgeCandidates", () => {
  const tids = wedgeCandidates(parsePs(PS_A)).map((t) => t.tid);
  // rt0 parked: exempt; rt1 in D elsewhere: candidate; python3 is one through its driver wait channel;
  // the kworker in io_schedule and the S task are not
  assert.deepEqual(tids, [1202, 1401, 1500, 1600]);
});

test("stillStuck keeps only same tid in the same wchan", () => {
  const PS_B = `
  1202   1202 D    nv_rs_gsp_rpc_wait        nvidia_rs_rt1
  1400   1401 D    nv_open_q_other           nv_open_q
  1201   1201 D    nv_rs_runtime_park_wait   nvidia_rs_rt0
`;
  // 1401 changed wchan, 1600 vanished
  assert.deepEqual(stillStuck(parsePs(PS_A), parsePs(PS_B)).map((t) => t.tid), [1202]);
  assert.deepEqual(stillStuck(parsePs(PS_A), []), []);
});

test("parseGspUp: last line per GPU wins, numbers are hex", () => {
  const log = [
    "nvidia_rs 0000:05:00.0: ga10x: GSP-RM up: ms after booter-load, result 9 0 0 0",
    "nvidia_rs 0000:06:00.0: ga10x: GSP-RM up: ms after booter-load, result 4e20 65 0 0",
    "nvidia_rs 0000:05:00.0: ga10x: GSP-RM up: ms after booter-load, result 50b 0 0 0",
  ].join("\n");
  const up = parseGspUp(log);
  assert.equal(up.size, 2);
  assert.deepEqual(up.get("0000:05:00.0"), { bdf: "0000:05:00.0", ms: 0x50b, result: 0 });
  assert.deepEqual(up.get("0000:06:00.0"), { bdf: "0000:06:00.0", ms: 20000, result: 0x65 });
  assert.equal(parseGspUp("").size, 0);
});

test("hasStockBlacklist", () => {
  assert.equal(hasStockBlacklist("blacklist nvidia\n"), true);
  assert.equal(hasStockBlacklist("# managed\n  blacklist nvidia\n"), true);
  assert.equal(hasStockBlacklist("install nvidia /bin/false\n"), true);
  assert.equal(hasStockBlacklist("options nvidia_rs runtime_engines=1 pci_target=*\n"), false);
  assert.equal(hasStockBlacklist("blacklist nouveau\n"), false);
  assert.equal(hasStockBlacklist("blacklist nvidia_drm\n"), false); // `_` is a word char: no \b after "nvidia"
  assert.equal(hasStockBlacklist("# blacklist nvidia\n"), false);
  // modprobe reads "-" and "_" alike, so the hyphenated sibling must not count either
  assert.equal(hasStockBlacklist("blacklist nvidia-drm\n"), false);
});

test("trialChoices", () => {
  const gpus = [
    { bdf: "0000:06:00.0", label: "RTX 5070 Ti", trialOrder: 3 },
    { bdf: "0000:05:00.0", label: "RTX 5060 Ti", trialOrder: 1 },
  ];
  const fresh = trialChoices(gpus, []);
  assert.deepEqual(fresh.map((c) => c.bdfs), [["0000:05:00.0"], ["0000:05:00.0", "0000:06:00.0"], ["0000:06:00.0"]]);
  assert.equal(fresh[0].label, "RTX 5060 Ti only (0000:05:00.0)");
  assert.equal(fresh[1].label, "all 2 cards");
  const after = trialChoices(gpus, ["0000:06:00.0"]);
  assert.equal(after[0].label, "all 2 cards");
  assert.equal(after.length, 3);
  const one = trialChoices([gpus[0]], []);
  assert.deepEqual(one, [{ label: "RTX 5070 Ti only (0000:06:00.0)", bdfs: ["0000:06:00.0"] }]);
  assert.deepEqual(trialChoices([], []), []);
});

test("KNOWN_GPUS", () => {
  assert.equal(KNOWN_GPUS["0x2d04"].name, "GeForce RTX 5060 Ti");
  assert.equal(KNOWN_GPUS["0x2c05"].name, "GeForce RTX 5070 Ti");
  assert.ok(KNOWN_GPUS["0x2d04"].trialOrder < KNOWN_GPUS["0x2c05"].trialOrder);
});

test("parsePacmanModified", () => {
  // `LC_ALL=C pacman -Qkk nvidia-utils` on a host where libcuda was patched by hand
  const out = [
    "warning: nvidia-utils: /usr/lib/libcuda.so.1 (Symlink path mismatch)",
    "warning: nvidia-utils: /usr/lib/libcuda.so.620.85.02 (Modification time mismatch)",
    "warning: nvidia-utils: /usr/lib/libcuda.so.620.85.02 (SHA256 checksum mismatch)",
    "nvidia-utils: 278 total files, 2 altered files",
  ].join("\n");
  assert.deepEqual(parsePacmanModified(out), ["/usr/lib/libcuda.so.620.85.02"]);
  assert.deepEqual(parsePacmanModified("nvidia-utils: 278 total files, 0 altered files\n"), []);
});
