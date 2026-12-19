// Process execution, logging and prompts. Everything that changes the machine goes through exec()
// with `mutates: true`, which --dry-run turns into a printed command.
import { spawn, spawnSync } from "node:child_process";
import { appendFileSync, mkdirSync } from "node:fs";
import { dirname } from "node:path";
import { createInterface } from "node:readline/promises";
import { styleText } from "node:util";
import { renderCommand } from "./plan.ts";

export type Ctx = {
  /** Repository root. */
  repo: string;
  /** target/rtx50-wizard: downloads, logs and the state file. */
  work: string;
  dryRun: boolean;
  logFile: string;
};

export function log(ctx: Ctx, text: string): void {
  mkdirSync(dirname(ctx.logFile), { recursive: true });
  // Appended line by line, so the log survives a hang or a reset in the middle of a step.
  appendFileSync(ctx.logFile, `${new Date().toISOString()} ${text}\n`);
}

export function say(ctx: Ctx, text = ""): void {
  console.log(text);
  log(ctx, text);
}

type Level = "ok" | "warn" | "fail" | "info";
const MARK: Record<Level, [string, Parameters<typeof styleText>[0]]> = {
  ok: ["OK  ", "green"], warn: ["WARN", "yellow"], fail: ["FAIL", "red"], info: ["INFO", "cyan"],
};

export function report(ctx: Ctx, level: Level, text: string): void {
  const [mark, color] = MARK[level];
  console.log(`${styleText(color, mark)} ${text}`);
  log(ctx, `${mark} ${text}`);
}

export function heading(ctx: Ctx, text: string): void {
  console.log(`\n${styleText("bold", `== ${text} ==`)}`);
  log(ctx, `== ${text} ==`);
}

export type Captured = { code: number | null; stdout: string; stderr: string; timedOut: boolean };

/** Runs a read-only command and returns its output. Also runs under --dry-run. */
export function capture(argv: string[], opts: { cwd?: string; timeoutMs?: number } = {}): Captured {
  const r = spawnSync(argv[0], argv.slice(1), {
    cwd: opts.cwd, encoding: "utf8", timeout: opts.timeoutMs ?? 30_000, maxBuffer: 64 << 20,
  });
  const timedOut = (r.error as NodeJS.ErrnoException | undefined)?.code === "ETIMEDOUT";
  return { code: r.status, stdout: r.stdout ?? "", stderr: r.stderr ?? "", timedOut };
}

export function have(cmd: string): boolean {
  return capture(["sh", "-c", 'command -v "$1" >/dev/null', "sh", cmd]).code === 0;
}

export type ExecOpts = {
  env?: Record<string, string>;
  cwd?: string;
  /** True when the command changes the system; such commands are only printed under --dry-run. */
  mutates: boolean;
  /**
   * Wraps the command in coreutils `timeout`. Required for anything that opens a GPU device node:
   * a timeout there is a stop signal, never something to retry.
   */
  timeoutSec?: number;
};

export type ExecResult = { code: number | null; timedOut: boolean; skipped: boolean };

/** Runs a command with its output on the terminal and in the log. */
export async function exec(ctx: Ctx, argv: string[], opts: ExecOpts): Promise<ExecResult> {
  const full = opts.timeoutSec ? ["timeout", "-k", "5", String(opts.timeoutSec), ...argv] : argv;
  const shown = renderCommand(full, opts.env);
  if (ctx.dryRun && opts.mutates) {
    say(ctx, styleText("magenta", `[dry-run] would run: ${shown}`));
    return { code: 0, timedOut: false, skipped: true };
  }
  say(ctx, styleText("dim", `$ ${shown}`));
  const child = spawn(full[0], full.slice(1), {
    cwd: opts.cwd ?? ctx.repo,
    env: { ...process.env, ...opts.env },
    stdio: ["inherit", "pipe", "pipe"],
  });
  const tee = (chunk: Buffer, out: NodeJS.WriteStream): void => {
    out.write(chunk);
    log(ctx, chunk.toString().trimEnd());
  };
  child.stdout.on("data", (c: Buffer) => tee(c, process.stdout));
  child.stderr.on("data", (c: Buffer) => tee(c, process.stderr));
  const code = await new Promise<number | null>((resolve) => {
    child.on("error", (e) => { say(ctx, `cannot start ${full[0]}: ${e.message}`); resolve(127); });
    child.on("close", (c) => resolve(c));
  });
  // coreutils timeout exits 124 when the limit fired, 137 when it had to send KILL.
  const timedOut = opts.timeoutSec !== undefined && (code === 124 || code === 137);
  log(ctx, `exit ${code}${timedOut ? " (timed out)" : ""}`);
  return { code, timedOut, skipped: false };
}

async function ask(question: string): Promise<string> {
  const rl = createInterface({ input: process.stdin, output: process.stdout });
  try {
    return (await rl.question(question)).trim();
  } finally {
    rl.close();
  }
}

/**
 * Yes/no question. With `word`, the user has to type that word: used before steps that take the
 * GPUs away from the running driver. Without a terminal the answer is no, except under --dry-run
 * where nothing is executed anyway and the whole flow should be shown.
 */
export async function confirm(ctx: Ctx, question: string, word?: string): Promise<boolean> {
  if (ctx.dryRun) {
    say(ctx, styleText("magenta", `[dry-run] ${question} -> assuming yes`));
    return true;
  }
  if (!process.stdin.isTTY) {
    say(ctx, `${question} -> no terminal to ask on, assuming no`);
    return false;
  }
  const answer = await ask(word ? `${question}\nType "${word}" to continue: ` : `${question} [y/N] `);
  log(ctx, `${question} -> ${JSON.stringify(answer)}`);
  return word ? answer === word : /^y(es)?$/i.test(answer);
}

/** Numbered menu; the first option is the recommended one and the default. */
export async function choose(ctx: Ctx, question: string, options: string[]): Promise<number> {
  say(ctx, question);
  options.forEach((o, i) => say(ctx, `  ${i + 1}) ${o}${i === 0 ? "  (recommended)" : ""}`));
  if (ctx.dryRun || !process.stdin.isTTY) {
    say(ctx, styleText("magenta", "-> taking option 1 (no prompt in this mode)"));
    return 0;
  }
  for (;;) {
    const answer = await ask(`Choice [1-${options.length}, default 1]: `);
    const n = answer === "" ? 1 : Number(answer);
    if (Number.isInteger(n) && n >= 1 && n <= options.length) {
      log(ctx, `choice ${n}: ${options[n - 1]}`);
      return n - 1;
    }
  }
}

export async function pause(ctx: Ctx, text: string): Promise<void> {
  if (ctx.dryRun || !process.stdin.isTTY) return;
  await ask(`${text} (Enter to continue) `);
}
