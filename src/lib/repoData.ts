import { useEffect, useRef, useState, type Dispatch, type SetStateAction } from "react";
import { Channel, invoke } from "@tauri-apps/api/core";
import type {
  ArtLayer,
  Branch,
  Commit,
  DiffEntry,
  FileStatus,
  Stash,
  WorkingChange,
} from "../types";
import { inTauri } from "./tauri";
import { timed } from "./perf";
import { mockBranches, mockCommits, mockDiff, mockEnabled } from "./mockRepo";
import { sameValue } from "./sameValue";

/** Shape returned by the `list_commits` Tauri command (serde camelCase). */
interface BackendCommit {
  id: string;
  hash: string;
  message: string;
  author: string;
  timestamp: string;
  parents: string[];
  branch?: string;
  restoredFrom?: string;
  files: { path: string; status: string; content: string | null; isKra: boolean }[];
}

/**
 * Real commit history for `path` via `list_commits`, newest-first and mapped to the
 * frontend `Commit` shape (the graph + inspector consume it). Empty in a plain browser
 * (no backend). `nonce` lets callers force a refetch (e.g. after committing).
 *
 * `allBranches` widens the scope from the current branch's tip to every branch's — the Version
 * Map's "show all lines" mode. Off by default, so the legacy history graph, the inspector and the
 * performance tab keep seeing exactly the current branch. An empty `path` skips the fetch
 * entirely, which is how the map turns its extra all-branches call off without breaking the
 * rules of hooks.
 */
export function useCommits(path: string, nonce = 0, allBranches = false): Commit[] {
  const [commits, setCommits] = useState<Commit[]>([]);

  useEffect(() => {
    // No backend in a plain browser (`npm run dev`) — history stays empty, unless the dev-only
    // `?mock` fixture is on (see lib/mockRepo.ts).
    if (!inTauri()) {
      setCommits(path && mockEnabled() ? mockCommits(allBranches) : []);
      return;
    }
    if (!path) {
      setCommits([]);
      return;
    }
    let cancelled = false;
    invoke<BackendCommit[]>("list_commits", { path, allBranches })
      .then((cs) => {
        if (cancelled) return;
        // Backend stores oldest-first; the graph expects newest-first.
        const mapped = cs
          .map(
            (c): Commit => ({
              id: c.id,
              hash: c.hash,
              message: c.message,
              author: c.author,
              timestamp: c.timestamp,
              parents: c.parents,
              // Pre-branching commits are stamped "" — leave those unset.
              branch: c.branch || undefined,
              restoredFrom: c.restoredFrom,
              changes: c.files.map((f) => ({ path: f.path, status: f.status as FileStatus })),
            })
          )
          .reverse();
        setCommits(mapped);
      })
      .catch(() => {
        if (!cancelled) setCommits([]);
      });
    return () => {
      cancelled = true;
    };
  }, [path, nonce, allBranches]);

  return commits;
}

/**
 * Real working-tree changes for `path` via `scan_repository` (staged is a UI-only flag —
 * the backend has no notion of it). Lifted out of `ChangesPanel` so `Sidebar`'s "discard
 * current changes" action can see the same staged/unstaged split without a second scan.
 * Empty in a plain browser (no backend). `nonce` forces a refetch (e.g. after committing).
 */
export function useWorkingChanges(
  path: string | null,
  nonce: number,
  setScanning: (v: boolean) => void
): {
  items: WorkingChange[];
  setItems: Dispatch<SetStateAction<WorkingChange[]>>;
  error: string | null;
} {
  const [items, setItems] = useState<WorkingChange[]>([]);
  const [error, setError] = useState<string | null>(null);

  useEffect(() => {
    if (!inTauri() || !path) {
      setItems([]);
      return;
    }
    let cancelled = false;
    setScanning(true);
    invoke<WorkingChange[]>("scan_repository", { path })
      .then((changes) => {
        if (!cancelled) {
          setItems(changes);
          setError(null);
        }
      })
      .catch((e) => {
        if (!cancelled) {
          setItems([]);
          setError(String(e));
        }
      })
      .finally(() => {
        if (!cancelled) setScanning(false);
      });
    return () => {
      cancelled = true;
    };
  }, [path, nonce, setScanning]);

  return { items, setItems, error };
}

/** Shape returned by the branch Tauri commands (serde camelCase). */
interface BackendBranch {
  name: string;
  tip: string | null;
  current: boolean;
}

function mapBranches(bs: BackendBranch[]): Branch[] {
  return bs.map((b) => ({
    name: b.name,
    kind: b.current ? "current" : "local",
    tip: b.tip,
  }));
}

/**
 * Local branches for `path` via `list_branches` (current branch flagged, tips included).
 * Empty in a plain browser (no backend). `nonce` forces a refetch after any
 * branch mutation (create/switch/merge/delete all bump the shared refresh nonce).
 */
export function useBranches(path: string, nonce = 0): Branch[] {
  const [branches, setBranches] = useState<Branch[]>([]);

  useEffect(() => {
    // No backend in a plain browser — a fresh repo always shows "main" via AppShell's fallback.
    if (!inTauri()) {
      setBranches(mockEnabled() ? mockBranches() : []);
      return;
    }
    let cancelled = false;
    invoke<BackendBranch[]>("list_branches", { path })
      .then((bs) => {
        if (!cancelled) setBranches(mapBranches(bs));
      })
      .catch(() => {
        if (!cancelled) setBranches([]);
      });
    return () => {
      cancelled = true;
    };
  }, [path, nonce]);

  return branches;
}

/** The set-aside shelf, newest first (the backend already reverses it). */
export function useStashes(path: string | null, nonce = 0): Stash[] {
  const [stashes, setStashes] = useState<Stash[]>([]);

  useEffect(() => {
    // No backend in a plain browser — the shelf is always empty and the actions are no-ops.
    if (!inTauri() || !path) {
      setStashes([]);
      return;
    }
    let cancelled = false;
    invoke<Stash[]>("list_stashes", { path })
      .then((s) => {
        if (!cancelled) setStashes(s);
      })
      .catch(() => {
        if (!cancelled) setStashes([]);
      });
    return () => {
      cancelled = true;
    };
  }, [path, nonce]);

  return stashes;
}

/** A diff result plus any backend error, so callers can show a message instead of a blank panel. */
export interface DiffResult {
  entries: DiffEntry[];
  error: string | null;
  /** True while the diff is being fetched, so the UI can show a "diffing…" indicator. */
  loading: boolean;
}

/**
 * The visual diff for a single commit via `commit_diff` (art files carry real per-layer PNG
 * rasters + a composite; other files get a minimal text entry). Empty in a plain browser
 * (no backend). `nonce` forces a refetch after a mutating command (rollback/undo).
 * A backend failure surfaces via `error` rather than silently blanking the panel.
 */
/**
 * Session cache of `commit_diff` results, so re-clicking a commit renders instantly instead of
 * re-running the backend diff. Commits are immutable by id (and so is their parent tree), so
 * entries never invalidate — mutations don't touch the key, and a commit removed by undo just
 * ages out of the LRU. Same LRU pattern as `layerCache` below, but a much larger cap: an entry is
 * a few KB now that rasters travel as `kvcimg` URLs rather than base64, and at the old 20 panning
 * the Version Map back and forth across a long history refetched nodes it had just drawn.
 */
const diffCache = new Map<string, DiffEntry[]>();
const DIFF_CACHE_MAX = 300;

/**
 * In-flight `commit_diff` calls by `path|commitId`, shared the way `workingDiffInflight` shares
 * `working_diff`: opening a Version Map node whose thumbnail is still loading asks for the very
 * same diff, and `commit_diff` is one of only two heavy permits.
 */
const diffInflight = new Map<string, Promise<DiffEntry[]>>();

export function useCommitDiff(path: string, commitId: string | null): DiffResult {
  const [result, setResult] = useState<DiffResult>({ entries: [], error: null, loading: false });

  useEffect(() => {
    if (!commitId) {
      setResult({ entries: [], error: null, loading: false });
      return;
    }
    if (!inTauri()) {
      setResult({ entries: mockEnabled() ? mockDiff(commitId) : [], error: null, loading: false });
      return;
    }
    const key = `${path}|${commitId}`;
    const cached = diffCache.get(key);
    if (cached) {
      diffCache.delete(key);
      diffCache.set(key, cached);
      setResult({ entries: cached, error: null, loading: false });
      return;
    }
    let cancelled = false;
    setResult({ entries: [], error: null, loading: true });
    let request = diffInflight.get(key);
    if (!request) {
      request = timed(path, "diff", invoke<DiffEntry[]>("commit_diff", { path, commitId }), () => ({
        commitId,
      }));
      diffInflight.set(key, request);
      // `then(clear, clear)`, not `finally` — see `workingDiffInflight`.
      const clear = () => diffInflight.delete(key);
      request.then(clear, clear);
    }
    request
      .then((entries) => {
        diffCache.set(key, entries);
        while (diffCache.size > DIFF_CACHE_MAX) {
          diffCache.delete(diffCache.keys().next().value!);
        }
        if (!cancelled) setResult({ entries, error: null, loading: false });
      })
      .catch((e) => {
        if (!cancelled) setResult({ entries: [], error: String(e), loading: false });
      });
    return () => {
      cancelled = true;
    };
  }, [path, commitId]);

  return result;
}

/**
 * Last-known `working_diff` result per `path|file`, so re-focusing a file (e.g. tabbing away to
 * the Version Map and back) can paint instantly instead of blanking to a spinner. Deliberately
 * *not* keyed on `nonce`: the working tree can have changed since, which is exactly why the
 * effect below still refetches behind the stale paint and replaces it once the real answer
 * lands — this is a "show something now" cache, not a correctness one.
 */
const workingDiffCache = new Map<string, DiffEntry[]>();
const WORKING_DIFF_CACHE_MAX = 20;

/**
 * In-flight `working_diff` calls keyed by `path|file|nonce`, so two components asking for the
 * same working diff at the same moment share one backend call instead of racing.
 *
 * This is not a micro-optimization: `working_diff` is `run_heavy`, and there are only **two**
 * heavy permits process-wide (`cpu::HEAVY_PERMITS`). `AppShell` and `ChangesPanel` are both
 * mounted in the Changes view and both want this exact diff, so the un-deduped version spent
 * the entire heavy budget on one answer — starving any diff or raster the user asked for next.
 */
const workingDiffInflight = new Map<string, Promise<DiffEntry[]>>();

/**
 * The visual diff for a single working-tree file (working copy vs its last committed version)
 * via `working_diff`. Empty when `file` is null or in a plain browser (no backend).
 * `nonce` forces a refetch after a rescan/commit.
 */
export function useWorkingDiff(path: string, file: string | null, nonce = 0): DiffResult {
  // Loading from the first render when there is a file to diff: starting at `false` let the
  // effect's own `true` arrive a frame late, and that frame drew the empty-diff state.
  const [result, setResult] = useState<DiffResult>({
    entries: [],
    error: null,
    loading: Boolean(file) && inTauri(),
  });

  useEffect(() => {
    if (!file || !inTauri()) {
      setResult({ entries: [], error: null, loading: false });
      return;
    }
    let cancelled = false;
    const key = `${path}|${file}`;
    const stale = workingDiffCache.get(key);
    setResult({ entries: stale ?? [], error: null, loading: true });
    // Share one backend call across concurrent callers (see `workingDiffInflight`). Keyed with
    // `nonce` so a refetch after a commit/rescan is never served by the previous generation's
    // in-flight promise.
    const reqKey = `${key}|${nonce}`;
    let request = workingDiffInflight.get(reqKey);
    if (!request) {
      request = timed(path, "diff", invoke<DiffEntry[]>("working_diff", { path, file }));
      workingDiffInflight.set(reqKey, request);
      // `then(clear, clear)` rather than `finally` — finally's derived promise would surface an
      // unhandled rejection when the request fails, since only the callers below catch it.
      const clear = () => workingDiffInflight.delete(reqKey);
      request.then(clear, clear);
    }
    request
      .then((fresh) => {
        // Same answer as the one on screen: keep that object, so everything memoized on it (the
        // row list, the layer navigator, the canvas) sees no change at all. Compared against this
        // caller's own previous result, not the shared cache, which the other caller of this
        // hook may already have overwritten with `fresh`.
        const entries = stale && sameValue(stale, fresh) ? stale : fresh;
        workingDiffCache.set(key, entries);
        while (workingDiffCache.size > WORKING_DIFF_CACHE_MAX) {
          workingDiffCache.delete(workingDiffCache.keys().next().value!);
        }
        if (!cancelled) setResult({ entries, error: null, loading: false });
      })
      .catch((e) => {
        if (!cancelled) setResult({ entries: stale ?? [], error: String(e), loading: false });
      });
    return () => {
      cancelled = true;
    };
  }, [path, file, nonce]);

  return result;
}

/**
 * The per-layer rasters (before/after) for one `.kra`, fetched lazily after the diff itself has
 * already rendered the composite + layer list. The backend **streams** each layer over a Tauri
 * `Channel` the moment its rasters finish (out of order), so the returned map grows layer by
 * layer and the UI can paint them progressively; `loading` stays true until the whole set has
 * arrived. Returns `null` in a plain browser (no backend) — callers fall back to whatever
 * layers the diff shipped.
 */
/**
 * Loaded layer rasters keyed by request identity, so revisiting a commit/file doesn't
 * re-rasterize on the backend. Committed layers are immutable by commit id, so their keys
 * ignore `nonce` and survive mutations; only the *working* side keys on `nonce`, since the
 * working copy genuinely changes. Capped small — entries are multi-MB data-URL payloads.
 */
const layerCache = new Map<string, Map<string, ArtLayer>>();
const LAYER_CACHE_MAX = 20;

/**
 * Drop the session diff/layer caches. Called on repository switch: keys embed the repo path
 * (so stale hits are impossible), but on the base64 fallback each retained entry is multi-MB —
 * without this a switch keeps the previous repo's payloads resident until LRU eviction.
 */
export function clearSessionCaches(): void {
  diffCache.clear();
  layerCache.clear();
  workingDiffCache.clear();
}

/** The settings knobs this repo's `.kvc/config.json` exposes (see `get_repo_config`). */
export interface RepoConfig {
  cacheMaxBytes: number;
  tilePixelDeltas: boolean;
  lowMemoryDiff: boolean;
}

/**
 * Per-repo settings via `get_repo_config`/`set_repo_config`, fetched once on mount (the
 * Settings modal only mounts this hook while open, so that's "fetch on open"). `null` while
 * loading or in a plain browser (no backend).
 */
export function useRepoConfig(path: string): {
  config: RepoConfig | null;
  error: string | null;
  update: (next: RepoConfig) => Promise<void>;
} {
  const [config, setConfig] = useState<RepoConfig | null>(null);
  const [error, setError] = useState<string | null>(null);

  useEffect(() => {
    if (!inTauri()) return;
    let cancelled = false;
    invoke<RepoConfig>("get_repo_config", { path })
      .then((c) => {
        if (!cancelled) setConfig(c);
      })
      .catch((e) => {
        if (!cancelled) setError(String(e));
      });
    return () => {
      cancelled = true;
    };
  }, [path]);

  const update = async (next: RepoConfig) => {
    if (!inTauri()) return;
    setError(null);
    try {
      await invoke("set_repo_config", {
        path,
        cacheMaxBytes: next.cacheMaxBytes,
        tilePixelDeltas: next.tilePixelDeltas,
        lowMemoryDiff: next.lowMemoryDiff,
      });
      setConfig(next);
    } catch (e) {
      setError(String(e));
    }
  };

  return { config, error, update };
}

/** One version's full-copy cost vs. what it added to the store, from `repo_storage_stats`. */
export interface VersionRow {
  version: number;
  commitId: string;
  message: string;
  fileCount: number;
  originalBytes: number;
  /** On-disk bytes this version added to the delta store (first-reference attribution). */
  storedBytes: number;
  /**
   * How long the engine took to save this version, from its history record — so it survives a
   * move or a restore, and exists for saves made from the Krita docker. Absent for merges,
   * restores and versions from before it was recorded.
   */
  saveMs?: number | null;
}

/** Shape of the `repo_storage_stats` command (serde camelCase) — feeds the Performance tab. */
export interface StorageStats {
  naiveBytes: number;
  actualBytes: number;
  savedBytes: number;
  perVersion: VersionRow[];
}

/**
 * Storage-savings report for `path` via `repo_storage_stats`: per-version original sizes plus
 * the delta store's real footprint. `stats` is `null` while loading, on fetch failure, or in a
 * plain browser (no backend) — `loading` distinguishes the first case so callers can render a
 * skeleton instead of an empty state. `nonce` refetches after a mutation (e.g. a new commit
 * grows the numbers), and `loading` goes true again on that refetch too.
 *
 * Fetched only while `active` (the Performance view is showing), and only when `path`/`nonce`
 * moved since the last answer — so switching back is instant. It used to run at startup and after
 * every version, undo, switch and focus refresh in every view, and on a long history of a large
 * painting the report is a heavy job (27 s at 200 versions before per-version sizes were recorded).
 */
export function useStorageStats(
  path: string,
  nonce = 0,
  active = true
): { stats: StorageStats | null; loading: boolean } {
  const [stats, setStats] = useState<StorageStats | null>(null);
  const [loading, setLoading] = useState(false);
  // The `path|nonce` the current `stats` answers.
  const answered = useRef<string | null>(null);

  useEffect(() => {
    if (!inTauri()) {
      setStats(null);
      setLoading(false);
      return;
    }
    const key = `${path}|${nonce}`;
    if (!active || answered.current === key) return;
    // Another artwork's numbers must not stand in while this one's load.
    if (!answered.current?.startsWith(`${path}|`)) setStats(null);
    let cancelled = false;
    setLoading(true);
    invoke<StorageStats>("repo_storage_stats", { path })
      .then((s) => {
        if (cancelled) return;
        setStats(s);
        answered.current = key;
      })
      .catch(() => {
        if (!cancelled) setStats(null);
      })
      .finally(() => {
        if (!cancelled) setLoading(false);
      });
    return () => {
      cancelled = true;
      // Left mid-fetch: the answer never landed, so nothing is showing a stale "loading".
      setLoading(false);
    };
  }, [path, nonce, active]);

  return { stats, loading };
}

export interface ArtLayersState {
  layers: Map<string, ArtLayer> | null;
  loading: boolean;
  /**
   * `layers` is the *previous* answer for this same file, kept on screen while a refresh runs so
   * the layer list doesn't drop to spinners for the length of the fetch. Only its rasters are
   * safe to use — its metadata (opacity, changes, prev…) may be out of date.
   */
  stale?: boolean;
}

export function useArtLayers(
  path: string,
  file: string,
  opts: { commitId: string | null; working: boolean; nonce?: number }
): ArtLayersState {
  const { commitId, working, nonce = 0 } = opts;
  const [state, setState] = useState<ArtLayersState>({ layers: null, loading: false });
  // The last completed answer, and which file it was for. A refresh of the same file (new nonce)
  // starts from it; another file or version never does.
  const lastDone = useRef<{ ident: string; layers: Map<string, ArtLayer> } | null>(null);

  useEffect(() => {
    if (!inTauri() || !file || (!working && !commitId)) {
      setState({ layers: null, loading: false });
      return;
    }
    const ident = `${path}|${file}|${working ? "working" : commitId}`;
    const key = working ? `${path}|${file}|working|${nonce}` : `${path}|${file}|${commitId}`;
    const cached = layerCache.get(key);
    if (cached) {
      // Refresh insertion order so hot entries survive eviction (Map iterates oldest-first).
      layerCache.delete(key);
      layerCache.set(key, cached);
      lastDone.current = { ident, layers: cached };
      setState({ layers: cached, loading: false });
      return;
    }
    let cancelled = false;
    const received = new Map<string, ArtLayer>();
    const previous = lastDone.current?.ident === ident ? lastDone.current.layers : null;
    setState(
      previous ? { layers: previous, loading: true, stale: true } : { layers: null, loading: true }
    );
    // Layers arrive one at a time as the backend finishes them. Fast layers can burst far
    // above frame rate, and every setState re-renders the whole diff viewer — coalesce
    // arrivals into one state flush per animation frame so they still pop in progressively
    // without a re-render per message.
    let frame: number | null = null;
    const flush = () => {
      frame = null;
      // Layers already streamed replace the old ones one by one; the rest keep their old raster
      // until theirs lands (the consumer only trusts a stale layer's pixels).
      if (!cancelled) {
        setState(
          previous
            ? { layers: new Map([...previous, ...received]), loading: true, stale: true }
            : { layers: new Map(received), loading: true }
        );
      }
    };
    const onLayer = new Channel<ArtLayer>();
    onLayer.onmessage = (layer) => {
      if (cancelled) return;
      received.set(layer.id, layer);
      if (frame == null) frame = requestAnimationFrame(flush);
    };
    const req = working
      ? invoke("working_layers", { path, file, onLayer })
      : invoke("commit_layers", { path, commitId, file, onLayer });
    req
      .then(() => {
        // Only a completed, non-cancelled request may seed the cache. A cancelled one has
        // dropped every streamed layer (see onmessage), so its `received` is empty/partial —
        // caching it would poison the key and make a later revisit render zero layers.
        if (cancelled) return;
        if (frame != null) {
          cancelAnimationFrame(frame);
          frame = null;
        }
        // A refresh that comes back identical keeps the previous layer objects (and the previous
        // map when nothing differs at all), so the navigator's memoized rows and the canvas see
        // no change instead of re-rendering every thumbnail with the same pixels.
        let identical = previous != null && previous.size === received.size;
        for (const [id, layer] of received) {
          const before = previous?.get(id);
          if (before && sameValue(before, layer)) received.set(id, before);
          else identical = false;
        }
        const done = identical && previous ? previous : received;
        layerCache.set(key, done);
        while (layerCache.size > LAYER_CACHE_MAX) {
          layerCache.delete(layerCache.keys().next().value!);
        }
        lastDone.current = { ident, layers: done };
        setState({ layers: done, loading: false });
      })
      .catch(() => {
        if (!cancelled) setState((s) => ({ ...s, loading: false }));
      });
    return () => {
      cancelled = true;
      if (frame != null) cancelAnimationFrame(frame);
    };
  }, [path, file, commitId, working, nonce]);

  return state;
}
