// Client-side operation timing for the Performance report. Durations are measured as the
// invoke round-trip (what the user actually waits through, incl. the streamed layer diff) and
// stored in the artwork's own history folder (`<store>/timings.json`, via `record_timings` /
// `read_timings` — see src-tauri/src/timings.rs), so they move with it through a folder move or
// a backup and restore. They used to live in localStorage keyed by the artwork's path, which left
// them behind on every move. A version's own save time is also in its history record
// (`VersionRow.saveMs`), which covers saves made from the Krita docker too.

import { useEffect, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { inTauri } from "./tauri";

export type PerfOp = "commit" | "switch" | "merge" | "diff" | string;

export interface PerfSample {
  op: PerfOp;
  /** Round-trip duration in milliseconds. */
  ms: number;
  /** Unix epoch ms when it completed. */
  ts: number;
  /** Commit this sample belongs to, when known (a commit's own id, or the diffed commit). */
  commitId?: string;
}

// The old home. Read once per artwork to carry its samples over, then removed.
const legacyKey = (repoPath: string) => `krita-vc:perf:${repoPath}`;

// Anyone showing timings for a path, told when a new sample for it has landed — a sample is
// written after the operation's own refresh has already fired, so the nonce alone would miss it.
const listeners = new Set<(repoPath: string) => void>();

/** Move any samples still in localStorage for `repoPath` into its store, then drop the key. */
async function carryOverLegacy(repoPath: string): Promise<void> {
  if (typeof localStorage === "undefined") return;
  const key = legacyKey(repoPath);
  const raw = localStorage.getItem(key);
  if (raw == null) return;
  let samples: PerfSample[] = [];
  try {
    const parsed = JSON.parse(raw);
    if (Array.isArray(parsed)) samples = parsed as PerfSample[];
  } catch {
    // unreadable: nothing worth carrying
  }
  // Removed only once the store has them; a failed write leaves the key for the next try.
  if (samples.length > 0) await invoke("record_timings", { path: repoPath, samples });
  localStorage.removeItem(key);
}

async function readTimings(repoPath: string): Promise<PerfSample[]> {
  if (!repoPath || !inTauri()) return [];
  try {
    await carryOverLegacy(repoPath);
  } catch {
    // best-effort: show what the store has
  }
  try {
    return await invoke<PerfSample[]>("read_timings", { path: repoPath });
  } catch {
    return [];
  }
}

/** This artwork's samples, oldest first; reloads on `nonce` and whenever a new one is recorded. */
export function useTimings(repoPath: string, nonce: number): PerfSample[] {
  const [samples, setSamples] = useState<PerfSample[]>([]);
  const [bump, setBump] = useState(0);
  useEffect(() => {
    const onRecord = (p: string) => {
      if (p === repoPath) setBump((n) => n + 1);
    };
    listeners.add(onRecord);
    return () => {
      listeners.delete(onRecord);
    };
  }, [repoPath]);
  useEffect(() => {
    let live = true;
    readTimings(repoPath).then((s) => {
      if (live) setSamples(s);
    });
    return () => {
      live = false;
    };
  }, [repoPath, nonce, bump]);
  return samples;
}

function record(repoPath: string, sample: PerfSample): void {
  if (!repoPath || !inTauri()) return;
  invoke("record_timings", { path: repoPath, samples: [sample] })
    .then(() => listeners.forEach((l) => l(repoPath)))
    .catch(() => {
      // best-effort telemetry: a timing that can't be written is just not shown
    });
}

/**
 * Time the round-trip of `p`, recording a sample on success. Failures rethrow without being
 * recorded (a fast error would skew the averages). Returns `p`'s resolved value. `meta` can pull
 * extra fields (e.g. the resulting commit id) off the resolved value into the sample.
 */
export async function timed<T>(
  repoPath: string,
  op: PerfOp,
  p: Promise<T>,
  meta?: (value: T) => { commitId?: string }
): Promise<T> {
  const start = performance.now();
  const value = await p; // rejections propagate, unrecorded
  record(repoPath, { op, ms: performance.now() - start, ts: Date.now(), ...meta?.(value) });
  return value;
}

export interface OpSummary {
  op: PerfOp;
  avgMs: number;
  count: number;
}

/** Mean duration + sample count per op, in a stable order. */
export function summarizeTimings(samples: PerfSample[]): Map<PerfOp, OpSummary> {
  const acc = new Map<PerfOp, { total: number; count: number }>();
  for (const s of samples) {
    const cur = acc.get(s.op) ?? { total: 0, count: 0 };
    cur.total += s.ms;
    cur.count += 1;
    acc.set(s.op, cur);
  }
  const out = new Map<PerfOp, OpSummary>();
  for (const [op, { total, count }] of acc) {
    out.set(op, { op, avgMs: total / count, count });
  }
  return out;
}

export interface CommitTiming {
  /** Latest `commit` sample for this commit. */
  saveMs?: number;
  /** Latest `diff` sample tied to this commit. */
  compareMs?: number;
}

// Ops that create a version, in case a card's "save time" comes from a merge or rollback rather
// than a plain commit. `commit` is authoritative (see below).
const SAVE_OPS = new Set<PerfOp>(["merge", "rollback"]);

/**
 * Save/compare time per commit id. Samples are ordered oldest-first, so a later sample for the
 * same commit overwrites an earlier one (latest wins). Two passes so a plain `commit` always wins
 * the save slot: merge/rollback only fill it where no commit sample exists (e.g. a fast-forward
 * merge must not clobber the real commit time of a pre-existing version).
 */
export function timingByCommit(samples: PerfSample[]): Map<string, CommitTiming> {
  const out = new Map<string, CommitTiming>();
  const get = (id: string) => {
    const cur = out.get(id) ?? {};
    out.set(id, cur);
    return cur;
  };
  for (const s of samples) {
    if (!s.commitId) continue;
    if (s.op === "commit") get(s.commitId).saveMs = s.ms;
    else if (s.op === "diff") get(s.commitId).compareMs = s.ms;
  }
  for (const s of samples) {
    if (!s.commitId || !SAVE_OPS.has(s.op)) continue;
    const cur = get(s.commitId);
    if (cur.saveMs == null) cur.saveMs = s.ms;
  }
  return out;
}
