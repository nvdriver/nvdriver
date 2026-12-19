// What the wizard remembers between runs: target/rtx50-wizard/state.json.
import { mkdirSync, readFileSync, renameSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import type { Ctx } from "./run.ts";

export type State = {
  schema: 1;
  /** The current trial or persistent install, set by `trial`/`persist`, cleared by `rollback`. */
  active?: {
    mode: "trial" | "persist";
    targets: string[];
    kernel: string;
    commit: string;
    startedAt: string;
    /** Kernel taint before nvidia_rs was loaded; later checks only react to new bits. */
    baselineTaint: number;
    /** The wizard stopped nvidia-persistenced and owes a restart once stock is back. */
    stoppedPersistenced: boolean;
  };
  /** GPUs that passed `verify`, by PCI address. */
  verified: Record<string, { at: string; kernel: string; commit: string; cudaSmoke: "pass" | "skipped" }>;
};

function file(ctx: Ctx): string {
  return join(ctx.work, "state.json");
}

export function loadState(ctx: Ctx): State {
  try {
    const s = JSON.parse(readFileSync(file(ctx), "utf8")) as State;
    if (s.schema === 1 && s.verified) return s;
  } catch { /* first run */ }
  return { schema: 1, verified: {} };
}

export function saveState(ctx: Ctx, state: State): void {
  if (ctx.dryRun) return;
  mkdirSync(ctx.work, { recursive: true });
  const tmp = `${file(ctx)}.tmp`;
  writeFileSync(tmp, `${JSON.stringify(state, null, 2)}\n`);
  renameSync(tmp, file(ctx));
}
