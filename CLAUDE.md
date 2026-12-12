# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## Project status

Tauri 2 + React 19 + TypeScript desktop app — a version-control client for Krita art files.
This is a **local-only VCS**: there is intentionally **no remote/push/pull/sync** — no remotes,
no fetch, no cloud sync. The UI exposes only local operations (commit history, local branches,
working-tree changes). Don't add remote-facing affordances unless the project scope changes.
The Rust side is a **working custom local VCS** — its own store (not git), with a `.kra`
tile-delta engine (`src-tauri/src/`: `repo`, `scan`, `commit`, `delta`, `kra`, `tiles`, `branch`,
`gc`, `check`, `palette`, `stash`, `merge`, `stage`, `raster`, `cpu`, `diskspace`, `ops_log`;
commands in `commands.rs`).

**One `.kra` document = one history** (v2.0.0; see
[`docs/per-document-tracking.md`](docs/per-document-tracking.md)). The unit the app versions is a
single artwork, not a folder of them — artists work per painting, and a folder-wide history with a
"which files go in this version" step was the biggest conceptual tax the app charged. Each
document's store is **entirely self-contained** (its own `objects/`, `chains/`, `cache/`,
`commits.log`, `branches.json`, `stashes.json`, `index.json`, `config.json`) and they sit side by
side in one hidden `.kvc/` container beside the artwork:
`artfolder/.kvc/<slug>/`. The container is what keeps a folder of seven tracked paintings from
sprouting seven folders; **nothing is shared between the stores inside it**, and that is
load-bearing — sharing `objects/` is what would force a `Project`/`Document` split, a GC root
union, and a sweep able to delete another artwork's blobs. Cross-document tile dedup is the only
loss and it's worth ~nothing (dedup pays off *within* one painting's history, which is untouched).
`Repo` therefore carries **two paths**: `root` (the folder holding the document — what working-tree
writes `safe_join` onto) and `store` (history). `store_dir_for` is the single place that decides,
honouring an app-global custom store root read from
`%LOCALAPPDATA%/com.zeru-sakamoto.krita-vc/storeRoot.json` — deliberately *not* per-repo `Config`,
since the `kvc` CLI never sees the app's settings and must resolve the same store; it's cached in
a `RwLock` because `store_dir_for` now runs on every command. `doc.json` records
`{relpath, displayName, createdAt}` and `Repo::doc` carries it, so the tracked document is known
before the first commit (the index only knows *committed* files). Three failure states, and
conflating two of them loses data: opens / `NotARepo` (never versioned) / **`StoreUnreachable`**
(history on a drive that isn't mounted) — answering the third like the second would mint an empty
store and orphan every saved version, so `locate_failure` is a pure function precisely so the rule
is testable without touching the process-global root. `Repo::delete` removes the **store**, never
the artwork (the folder model deleted the art too), and takes the container with it when empty.
**There is no migration** — v1 folder repositories are simply not readable, which was free because
the app had no users.

**Tracking**: only `.kra` (`scan::is_supported`, a **suffix match on the whole relpath** so
Krita's autosave artifact `foo.kra-autosave.kra` — which ends in `.kra` — is rejected explicitly).
Standalone palettes (`.gpl`/`.kpl`/`.aco`/`.ase`) are **not** tracked; a `.kra`'s *embedded*
document palettes are still parsed and diffed off the `.kra` itself, which is where the value was
and the observation that motivated the whole change. `is_supported` no longer gates a walk —
**there is no walk**: a store tracks one designated document, so `scan_detailed` stats one path
(keeping the racy-clean guard against the index's own mtime). Scanning an art folder holding fifty
400 MB `.kra` files costs one `stat`. A **saved-but-unversioned** document fails that fast path by
definition, and it's the normal state while painting, so it's read and hashed **once per save, not
once per scan**: the scan records size+mtime+hash in `<store>/worktree.json` and answers `"M"` from
it while both still match (the same racy-clean guard, against the sidecar's own mtime; a
best-effort cache — never backed up, a missing one only means the next scan reads). A document with
no versions yet is `U` without a read. Only `keep_bytes == false` scans use it; the commit path reads.

Storage layout inside one store: chains are **sharded per tiled entry** (`chains/`, lazy-loaded,
`KVCC2`-tagged bincode; `repo::shard_of`: one shard per layer's tiles or the composite's blocks,
one for the manifest + small entries), so a commit rewrites the shards of the layers it touched
and a command decodes only what it reads — sharding per tracked *file* meant one shard per store,
every tile version rewritten + fsynced each commit. A store from before keeps everything in its
document shard; `ChainStore::load` splits it in memory and the next save persists the split, tile
shards **before** the shrunken document shard (a crash in between just splits again). A key in both
files is **merged, not chosen** (`repo::merge_versions`: its own shard's versions, then any the
document shard adds): a release up to v2.1.0 looks for every chain in the document shard, so
committing to a split store it records tile chains there, and taking one copy dropped those
versions for good. The commit log is **append-only JSON-lines**
(`commits.log`; a commit appends one line, recording the `storedBytes` it wrote), stashes live in
`stashes.json` (absent = empty shelf), loose objects are sharded 256-way (`objects/<xx>/`), and a
commit with ≥32 new objects writes **one pack file** (`objects/pack/*.pack`) instead of loose
files — per-file creates dominated large commits on Windows. Reads ask the in-memory pack index
**first** and keep **one handle per pack** (`delta::PackFile`, positional reads): loose-first cost two
failed opens plus a fresh pack open per packed object (~88 µs vs 9.4 µs). **No v1 format is
readable** — monolithic `chains.bin`/`chains.json`, untagged shards, `commits.json`, `KVCP1` packs,
flat loose objects, the v1 config and the missing-`branches.json` migration were all deleted, since
v2.0.0 shipped with no migration from v1. **Stashing** ("Set aside" in Artist
Mode) parks working-tree changes off to the side of history and reverts the files on disk
(`stash.rs`, records in `stashes.json` — deliberately *not* `commits.log`, which would put
spurious version rows in the Performance tab and block undo). Stash content reuses the commit
path's relpath-keyed streams via the shared `commit::store_change`, so a stashed `.kra` dedups
its tiles against history for free; three orderings are load-bearing and each has a test —
a stash must **not** write `repo.index` (else the revert scans clean and silently keeps the
tree dirty), `create` must save **before** reverting (else a crash erases the work with no
record), and `pop` must write files **before** dropping the record (it gathers every input first,
then builds the merged or restored document **straight into the `.kvctmp`** —
`merge::merge_layers_into` / `commit::write_committed` — so a failed merge deletes its temp and
leaves the tree + shelf untouched; all-or-nothing because a stash holds at most one file). On a pop
**conflict** (a stashed path edited since), a conflicting **`.kra` is merged** — only the layers the
set-aside version actually **added or modified** are folded into the working file (`merge_layers`
takes the committed **ancestor** and skips incoming top-level layers unchanged since, matched by
uuid then compared on **content** — each `layers/layerN` data file canonicalized to its tiles
**sorted by position** (Krita's tile *order* isn't stable across saves, so equal tiles reconstruct
to different bytes; `canon_entry`), collected filename-independently (Krita renumbers `layerN`) —
plus a small curated metadata set [`name`/`opacity`/`compositeop`/`visible`/`x`/`y`]. Deliberately
**not** raw `<layer>` XML or whole-blob bytes: Krita rewrites volatile attrs like `selected` and
reshuffles tile order every save, so either would fold *every* layer in — the bug this had. `None`
ancestor folds all; an obscure metadata attr off the list is at worst not folded, never spuriously
duplicated), clashing top-level layer names suffixed ` [2]`, folded data
files + uuids remapped to fresh ids (`merge.rs`, `merge::merge_layers`, dep-free `roxmltree`-range +
string-token `.kra` surgery; every entry but `maindoc.xml` is **raw-copied**, and the ancestor is
rebuilt from `maindoc.xml` + the shared top-level layers' data files only, `stash::merge_ancestor`)
— so the artist reconciles by hand in Krita; it refuses (`MergeFailed`,
nothing written) on a different color space, or when the set-aside change is only outside the layer
stack (nothing to fold). **Any other conflict** still
hard-refuses the whole pop with `StashConflict` (prefix `"stash conflict"`, distinct from the
`"unsaved changes"` one) — a non-`.kra` file or a stashed *deletion* onto edited work. No
frontend/CLI change: a merged pop returns normally, so the existing "brought back" path applies.
See [`docs/stashes.md`](docs/stashes.md).
**Layer-subset staging** (`stage.rs`, `stage::stage_kra`) is how "save only these layers" works:
the store versions whole documents, so a partial commit **synthesizes** one — the working file
with every *unticked* top-level layer reverted to its committed form — and stores that. Reached
via `commit_selected`'s `layers` arg (`commit_snapshot(path, message, author, paths, layers)`, and
`kvc commit --layers '["<id>"]'`, a JSON array like `--paths`; the Krita docker never passes it).
**Top-level only**, the grain `merge.rs` already speaks (`layers_node`), so a group goes whole and
the XML can never reference a data file that wasn't copied. It reuses merge.rs's helpers but
differs from `merge_layers` in two ways that are load-bearing: **uuids are never remapped** (a
merge adds a second copy of a layer and must mint a fresh identity; staging *substitutes* the same
layer, and the preserved uuid is what makes the next diff recognise it), and **committed `layerN`
filenames are kept unless they actually collide** with a layer that survived — tile streams are
keyed `kra:{rel}:tile:{image}/layers/{layerN}:…`, so renaming unconditionally would re-store every
reverted tile under fresh keys and lose dedup against the history it just came from (and a kept
name also lets `commit_kra`'s crc32+size check reuse the whole entry without inflating it).
The committed side comes from **`stage::committed_subset`, not a full `reconstruct_kra`**: it
rebuilds `maindoc.xml` alone, plans the stack against it (`stage::plan_pieces`, shared with
`stage_kra` so the two can't disagree), then reconstructs only the reverted layers' data files via
`kra::reconstruct_kra_from`'s entry filter — one or two layers instead of the whole document plus a
`mergedimage.png` re-encode, nearly all of which was discarded. Every entry of the synthesized
archive but `maindoc.xml` is **raw-copied** (`raw_copy_file`/`raw_copy_file_rename`: compressed
bytes, crc32 and size carried over) — it is never written to disk and `commit_kra`'s reuse check
compares crc32+size of the *uncompressed* bytes, so recompressing (961 ms on a 105 MB painting, vs
35 ms to copy) could never change what gets stored; `maindoc.xml` alone is written, deflate level 1
(`stage::out_opts`). See [`docs/performance.md`](docs/performance.md#layer-subset-staging). Changes
outside the layer stack always come from the working file. **Two traps, each with a test in
`tests/staging.rs`.** The index must mark a partial commit **`TrackedFile.partial`**
(`ScanChange::partial` → `store_change`): the committed content isn't what's on disk, so the
artwork has to keep scanning dirty, and `scan_detailed`'s fast path skips a file whose size+mtime
match the index — which the working file's do. The flag is what `scan_detailed` consults *instead
of* re-reading: on a size+mtime match a `partial` entry reports `"M"` straight from the `stat`
(only when the caller didn't ask for bytes; the commit path needs them and reads on). This
replaced zeroing `size`/`mtime` to disarm the fast path's `(size, mtime) != (0, 0)` guard, which
worked but made **every** later scan read and blake3 the whole document — and `kvc status` is on
the Krita docker's 1.5s poll, so one partial commit meant a full read of the painting twice a
second, forever. `hash` stays the *synthesized* hash so a scan that does fall through (a same-tick
rewrite trips the racy-clean guard) still comes out `"M"`. And `mergedimage.png`/`preview.png` are **dropped** from the
synthesized archive rather than carried over, since they're Krita's renders of the whole stack and
would show layers the version doesn't contain — right down to the artist's file manager once it's
restored. Krita rewrites both on the next save; in the meantime `commands::stacked_composite_url`
composites the stack itself (`raster::composite_stack`, keyed by `kra::KraManifest::version_key`,
cached in the regenerable `cache/`) so the Version Map node isn't blank. That compositor models
source-over, per-layer opacity, `visible`, one level of group opacity and the five blend modes
`svgArt.ts` maps — the same ceiling the frontend's SVG stacker already had; masks and
filter/clone/vector layers render as plain paint. It only ever produces a preview, never document
data, which is why that gap is acceptable. The `.kra` composite
(`mergedimage.png`) is stored as **content-addressed 256px pixel blocks**
(`KraEntry::CompositePng`) instead of a full PNG per commit — the store's former dominant cost;
restores re-encode a valid PNG (pixels exact, bytes not Krita's original; ineligible PNGs stay
byte-exact `Raw`). Restored `.kra` files write tile entries **deflate-fast** (Stored left them
several× larger on disk), and restores **stream to disk**: switch/rollback (`kra::materialize_kra_into`,
reading the working file through a handle), discard, restore-file and a plain stash bring-back
(`kra::write_kra`) all build the zip straight into the `.kvctmp` beside the artwork through
`repo::write_file_atomic_with`, which fsyncs, then hashes it by **reading it back** (the zip writer
seeks back to patch headers, so it can't be hashed on the way out) and renames; builds run in 64 MB
chunks, so the peak is one chunk, never the whole document. An opt-in
`tilePixelDeltas` config flag (off by default) stores decoded tile pixels that bsdiff
across versions — mixed histories are safe via a per-ref `raw` flag. A user-facing **"Clean up
storage"** action (`cleanup_repository`, mark-and-sweep in `gc.rs`, dry-run powered confirm
modal in the **Settings modal**) reclaims history unreachable from any branch tip **or stash**
(stashes are GC roots — nothing in `commits.log` references them) **and** prunes the raster
cache (reported separately as `cacheBytesReclaimed`), sweeps stale `*.tmp` files, gates pack
rewrites on >25% dead, and consolidates small packs (the packs it merges are quarantined like any
other victim); the raster cache (`cache/`) is size-budgeted (`Config.cacheMaxBytes`, default
256 MB) with LRU pruning. The same cleanup ages out, after 14 days, the history a restore replaced
(`<store>.replaced-<time>/`) and old commit-log copies (`commits.log.<time>.bak`) — by the stamp in
the name, since a renamed folder keeps its contents' mtime (`gc::prune_aged`). **Data integrity**:
every working-tree write (switch/rollback/discard/stash-pop/restore-file), every loose-object and
pack write, and every raster-cache write goes temp-then-rename — `repo::write_file_atomic` appends
a `.kvctmp` suffix rather than substituting the extension (`with_extension` would collapse `a.kra`
and `a.gpl` onto one temp path), and the scan deletes an hour-old `.kvctmp` beside the artwork —
and the renames go through `repo::rename_retrying`, which waits out a Windows sharing violation
(OneDrive, antivirus) for about a second. State files, the `commits.log` append **and object/pack
payloads** are **fsynced** before the rename: an fsync makes only its own file durable, so without
it the fsynced chain shard/log line could survive a power cut that the object they name did not.
The same restore paths set `Repo::verify_reads`, which makes `reconstruct`
re-hash every object it rebuilds and refuse with `KvcError::Corrupt` — deliberately **off** for
diffs/previews, the hot loop, and a test pins both halves. The process-wide **parsed-manifest
cache** (`kra::load_manifest` → `Arc<KraManifest>`, keyed by store + content hash, LRU bounded at
400,000 tile references ≈ 65 MB; a manifest never changes, and a Version Map node's parent manifest
is its left neighbour's own) is **never read** by a `verify_reads` repo, since the diff path filled
it unverified (`manifests_are_cached_except_for_verified_reads`). Manifest patch chains are capped
at `delta::MANIFEST_CHAIN_MAX` (5, not the config's 20): a full snapshot every five versions costs
store space (it doubled the synthetic 200-version probe store, whose tiles are 49 bytes; real tiles
dwarf it) to bound a cold load. **History holes are refused, not
papered over** (each with a reproduction test in `tests/engine.rs`): `repo::parse_commit_log`
treats only an undecodable *last* line as a torn append; a bad line with good ones after it is
damage in place, so the store opens with every line that decodes and **every write refuses** with
`KvcError::DamagedHistory` (prefix `"version history is damaged"`, matched by `isDamagedHistoryError`
in `repository.tsx`) — `Repo::ensure_writable` at the top of each op that rewrites the artwork
before saving, and again in every `save`/`save_branches`/`save_stashes`. `gc::mark_live` refuses the
same way when the walk from a tip reaches a commit the log doesn't have (tip or parent), because
everything behind that gap would be swept. `Repo::save` writes `branches.json` **before** the log
when the log is *truncated* (undo: the tip must leave the undone commit before the log drops it;
`commits_truncated`), after it when appending. Every log rewrite first copies the old log to
`commits.log.<time>.bak`. A chain shard that exists but won't decode is noted as it loads and
`save` refuses before writing, renaming it to `<name>.bin.corrupt-<time>` (the retry then starts a
fresh shard) rather than write the empty shard it read as over it. `IoAt` carries the path on
every I/O error through `io_at`. A read-only `check_repository`
(`check.rs`, reusing the extracted `gc::mark_live`; also `kvc check` and Settings → Storage →
"Check for problems…") reports missing objects, broken chains, dangling tips, versions whose
parent is missing (`missingParent`), undecodable commit-log lines, undecodable or set-aside chain
shards (`badChains`) and unreadable packs; findings come back as a *successful* run, since
`{"error":…}` means the check itself failed. An opt-in **scrub** (`check_repository(scrub)`,
`kvc check --scrub true`) additionally re-hashes every live version's content by reusing
`Repo::reconstruct_cached` + `verify_reads` — IO over the whole store, so it is never automatic.
`reconstruct_cached`'s memo (`delta::ReconstructMemo`) keeps only the last four **patch bases** as
`Arc`s — it used to keep every version it rebuilt, so a scrub held the whole decompressed history
and marking held every manifest — and the scrub walks each stream in chain order to keep hitting it.
The `CheckModal` runs it over a **scope**, not just the open artwork: this one, every added one,
or only ones **never checked before** (`lib/checkedRepos.ts`, a `localStorage` set stamped by
`repository.tsx` after each run). A multi-repo pass can be cancelled *between* repos — nothing in
the codebase can abort a check mid-flight, so the one in flight always finishes. See
[`docs/data-integrity.md`](docs/data-integrity.md). Destructive operations (undo, discard,
cleanup, branch delete) additionally append to **`ops.log`** (`ops_log.rs`) — same JSON-lines
append + `sync_all` shape as `commits.log`, size-capped at 2 MB, truncate-oldest. Nothing reads
it; it exists so "my work disappeared" has a sequence to reconstruct from. And switch / rollback
take a cheap free-space precheck on the **artwork's** drive for the files they rewrite, and a commit
on the **store's** drive for its new objects once they're prepared (`commit_prepared_batch`) — no
doubling (`diskspace.rs`): atomic writes already made running out of disk *safe*, this just turns
it into a clear error, and over-asking refused versions exactly when space ran low. **Settings** (activity-bar
gear → `SettingsModal`) is the single home for user prefs, organized into four left-hand category
tabs (a static list regardless of whether a repository is selected — a tab whose settings need one
shows a plain "Open an artwork to see these settings." fallback rather than disappearing, so the tab set never jumps
around as you switch repos): **Appearance** (Artist-view toggle, a **custom title bar** toggle
(`windowChrome.tsx`, default **on** — the window boots with no OS-native chrome; `TopBar` doubles
as the draggable title bar with its own minimize/maximize/close controls via `@tauri-apps/api/window`,
and the preference is applied live through `setDecorations`, no restart needed — see the Shell
section below), the Version Map's **"Versions per row"** (`lib/mapRowLength.tsx`; Auto fits the
canvas, a number is a 0.7x-1.3x *target* for `wrapVersionMap`'s cuts, never an exact count), an
**author name** (`authorName.tsx`, persisted to `localStorage`, sent as the
`author` on new commits/merges/rollbacks, falling back to `"You"`), the theme picker, and "Replay
tour"), **Performance** (**"Background CPU use"** — app-global, so it renders *outside* the tab's
artwork gate and is labelled as applying everywhere; see the CPU headroom note below — plus the
per-artwork **`lowMemoryDiff`** toggle, which decodes a working-file diff one archive entry at a
time instead of holding the whole decompressed document in RAM: bounded peak memory for a little
extra CPU, off by default because the in-memory path is faster for interactive diffs, and purely
a diff-view knob that never affects stored data), **Storage** (per-artwork `cacheMaxBytes` +
`tilePixelDeltas` knobs — `get_repo_config`/`set_repo_config` → `Repo::save_config`, a config-only
write — plus "Clean up storage" and "Check for problems…", plus the app-global **"Where version
history is kept"** (`get_store_root`/`set_store_root`, also outside the artwork gate; default is
the hidden `.kvc/` container beside each artwork, and changing it moves nothing — it only decides
where the *next* artwork's store is created, which the copy says plainly rather than implying a
migration)), and **Set-Aside** (the shelf: every stash with its origin branch + age; per-row
remove and remove-all, confirms rendered as *sibling* modals per the `CleanupModal` pattern —
`Modal` has no portal). **Backup/restore** is **not** in Settings.
Backup is its own zip-icon `IconButton` in `ActivityBar.tsx`, directly above the Settings gear,
opening `BackupModal.tsx` — a **multi-select** of tracked artworks (all pre-ticked; more backup is
the safer default for a safety feature) that writes **one** archive via `backupRepositories` →
`export_repositories_zip` → `Repo::export_zip_multi`. Layout is `MANIFEST.json` plus one
`<dir>/` per artwork holding `<name>.kra` + `.kvc/<slug>/`, i.e. N copies of the single-document
on-disk shape, so plain extraction still yields tracked documents. `skip_in_backup` drops
`cache/` (regenerable, budgeted 256 MB *per store* — the largest disposable chunk), `trash/`,
`kvc.lock*`, `worktree.json` and `*.tmp`. The `.kra` (a zip) and `objects/`/`chains/` (zstd) are
**stored**, not deflated, and every file streams from its handle (`repo::zip_file`): deflating
already-compressed bytes at level 6 was 7.2 s of a 7.6 s backup for a 13% smaller archive. Only
JSON state and logs deflate. Each artwork is zipped **under its `RepoLock`** ("backing up") — the
Krita docker's `kvc` can write mid-backup, and a busy artwork lands in the failed list — and the
archive is written as `<dest>.partial`, renamed over `dest` only once verified, so a failed run
never destroys the same-day backup it would replace. This **replaced** the old one-zip-per-artwork "back up all"
(`export_repository_zip`, `backupAllRepositories`, `BackupAllResultModal` are gone).
Restore is **"Restore from a backup…"** in the `TopBar` switcher modal (`SwitchArtworkModal`, and
pointed at from the welcome screen — where a reinstall lands you), opening `RestoreModal.tsx`: `plan_restore`
resolves each artwork to its **original folder if it still exists**, else a per-artwork subfolder
of one you pick, and flags an occupied destination so that row defaults to **Skip** (Replace is
the only alternative — see below). A row occupied by an **already-tracked** artwork also offers
**"Compare versions"** (`RestoreCompareModal.tsx` → `compare_restore_versions` →
`Repo::backup_versions` + `open_light`), which is the only thing that makes Replace a decision
rather than a coin flip: Replace swaps out the on-disk history, and nothing else in the UI says
whether the backup is ahead of it or behind. Two text-only columns — `Version N`, message, age,
newest first, each side numbered positionally within itself the way `friendly.ts`'s
`versionNumbers` does (so the columns line up only when one history is a superset, which is the
case this exists for), with ids absent from the other side tagged — plus a "N only in the backup /
M only on this computer" summary, and Keep-mine/Use-the-backup buttons that just write the row's
tick. Deliberately no composites or diffs: imagery would need `commit_diff` per version
(`run_heavy`, uncached), and the question is answered by counts and messages.
`Repo::backup_versions` reads `commits.log` straight out of the zip (finding it by shape —
`<dir>/.kvc/<slug>/commits.log`, the slug being payload as everywhere else) through the shared
`parse_commit_log`, scoped to the manifest's `tipCommit` via `commit::ancestors` so both sides are
counted with `list_commits`' default scope. Then `import_repository_zip` → `Repo::import_zip`.
**The load-bearing rule: import treats the archive's `.kvc/<slug>/` path as payload, not a
destination.** It extracts the `.kra`, then recomputes `store_dir_for(&dest)` on *this* machine —
so with a custom store root set the tracking folders land under it and **no `.kvc/` is created
beside the artwork**, and with none they land beside it. Writing history anywhere other than what
`store_dir_for` returns would make every later `open`/`is_repo`/scan/commit and the `kvc` CLI look
straight past it; plain extraction under a custom root does exactly that, which is the pre-existing
bug restore exists to close (`import_follows_this_machines_store_root_in_both_directions` in
`tests/backup_store_root.rs` — its own test *binary*, since the store root is process-global state,
and it redirects the app-data dir so the suite never touches the developer's real setting).
Import **never renames**: the filename is baked into `doc.json`, `index.json` keys, chain shard
filenames, `Commit.files[].path` and every `kra:{relpath}:…` stream key, so a clash is
Replace-or-skip. Extraction is guarded by `safe_join` (zip-slip) and `read_entry_capped`
(decompression bomb), and every restored store is gated on `check::check_repository` before
`addRepositoryPath` puts it back in the list. **Replace keeps what it replaces, and a failed restore
changes nothing** (`import_one`): the incoming store is unpacked into `<store>.restoring` first, then
the current store and artwork are *renamed* aside (`<store>.replaced-<time>`,
`<name>.replaced-<time>.kra` — same volume, so it can't silently become a delete the way the old
Recycle Bin move did on network shares), each step undoing the earlier ones on failure;
`ImportResult.replacedArtwork`/`replacedHistory` say where they went. Tracking and restoring both
refuse a configured store root that's missing (`refuse_missing_store_root`, the `locate_failure`
rule) instead of recreating it empty — pinned by `tests/store_root_missing.rs`, its own binary for
the same reason as `backup_store_root.rs`. **Branching is real**:
`branches.json` maps branch name → tip
commit id (+ the current branch); create is O(1) (an optional base branch materializes that
branch's tree first, and `branch::create_branch_at` starts one at an **arbitrary commit** —
"go back to version 5 and try a different direction" — via the same `tree_at_commit` +
`materialize_tree` path, exposed as `create_branch`'s `commit:` arg, mutually exclusive with
`base:`; reached from the Version Map's **pick-a-version** mode, and deliberately **not** in the
`kvc` CLI, since the Krita plugin has no version picker to call it from), switch rewrites only files that differ between branch trees, merge fast-forwards or builds a two-parent merge commit (a `.kra` edited on both sides is merged
**per top-level layer** by `merge::merge_three_way`, uuid-matched and content-compared against the
merge base like `merge_layers`; a layer edited on both keeps both copies and flags `"C"`; only an
unmergeable pair, e.g. different color spaces, falls back to the source version winning, flagged
`"C"`. Taking the source's whole file used to drop every layer the current branch had added). Trees fold along the **first-parent chain** (`tree_at_commit`) — every
commit's `files` is by invariant the diff vs its first parent. `list_commits` is scoped to
commits reachable from the current branch tip unless its `allBranches` flag is set (default
false, so every existing caller is unchanged), which unions the reachable set over *every*
branch tip — the Version Map's "show all lines" mode. The frontend drives it via Tauri `invoke` in the
desktop shell (history, scan, commit, repo lifecycle, rollback/undo, branch create/switch/merge/
delete, stash create/pop/drop, and per-commit visual diffs). **There is no mock data by default**: in a plain browser
(`npm run dev`, no backend) the data hooks return empty results, repository/branch actions are
no-ops, and the status bar shows a "Browser preview" badge — browser mode is for UI work only.
The one exception is an explicitly opt-in dev fixture (`src/lib/mockRepo.ts`): loading
`http://localhost:1420/?mock` makes `useCommits`/`useBranches`/`useCommitDiff` return a
hand-written 12-version history with synthetic composites, so canvas/layout work (the Version
Map) can be seen without the desktop shell. It is gated on `import.meta.env.DEV` **and** the
query flag, so it is stripped from production builds and never fires by accident.
`.kra` diffs are real and load in two
stages: `commit_diff` returns the capped composite + layer metadata fast, then `commit_layers`/
`working_layers` **stream** per-layer rasters over a Tauri `Channel` as each finishes, with
capped PNGs persisted in a content-addressed `cache/` (see the diff viewer section).
In the desktop shell rasters ship as **`kvcimg://` URLs** served straight from that cache
(registered in `lib.rs`, handler `commands::serve_raster` — no base64, browser-cacheable);
outside the shell or on a cache-write failure they fall back to base64 data URLs.
Non-`.kra` diffs are still minimal. Rust tests live in `src-tauri/tests/`; the frontend has no test
runner yet — if you add one, update this file.

**CPU headroom** (`cpu.rs`): the engine deliberately does **not** take the whole machine. Rayon's
global pool would size to `num_cpus`, and with 17 `par_iter` sites nested three deep on both hot
paths (diff: layers → tiles → downscale rows; commit: entries → tiles → bsdiff/zstd/blake3) a
commit pinned every core at normal priority — starving Krita, which is often the very thing that
triggered the commit via the plugin. So we build **our own pool**: workers are born at
below-normal priority (`start_handler` → `SetThreadPriority`, Windows-only via `windows-sys`, no-op
elsewhere — this is the part that actually keeps the desktop responsive), sized to a user-set
percentage of logical cores (default 75%, min 1). The integration is **one line** —
`commands::run_heavy` is the funnel for every command that does parallel work (writes, diffs,
layer streams, the storage report) and nested `par_iter`s inherit the installing pool, so wrapping
that closure in `cpu::install` covers the entire engine; a unit test pins that inheritance because
everything depends on it. The cheap reads (`commands::run`: history, branches, the shelf, a scan,
settings) deliberately run **outside** the pool on their blocking thread: at the default budget a
2-core laptop's pool is **one worker**, a command holds its worker for its whole closure, so a
`list_commits` queued behind any serial stretch of a diff (a file read, a zip walk, an fsync) waited
it out — 1.9 s behind a 2 s job. `repo::hash_bytes` (the one parallel step a scan reaches) hashes
single-threaded when it isn't on a pool worker (`rayon::current_thread_index()`), rather than spill
onto rayon's unbudgeted global pool. The budget is app-global (the pool is
process-wide), so it lives in `localStorage` via `src/lib/cpuBudget.tsx` → `set_cpu_budget`, **not**
in the per-repo `Config`. Changing it swaps in a fresh pool with no restart. `cpu_budget_sweep` in
`tests/bench.rs` measures what the cap costs. Three things ride along with it:
the **`kvc` CLI** calls `cpu::lower_process_priority` (`SetPriorityClass`) and installs the pool
too — it needs it *more* than the app, since the plugin spawns it inside Krita's process tree
mid-paint; **concurrent heavy ops are capped at two** (`cpu::heavy_permit`, a
`tokio::sync::Semaphore`, taken by `commands::run_heavy` — cheap reads keep plain `run` so they
never queue behind a diff, for a permit or a worker), because cancelling a diff in the UI does *not*
cancel the backend and rapid history clicking otherwise stacked unbounded 64 MB decode buffers; and
the **plugin poll spawns at most one process per tick, usually none** — `kvc status` also emits the
branch list, free because the open already parsed `branches.json` (shared `branch_list` helper
with `run_branches`, pinned equal by `kvc_cli.rs`), and names its `store`, so
`kvc_client.status_cached` reuses the last answer while the document and the store's
`index.json`/`branches.json`/`stashes.json` keep their `(mtime, size)` (key taken *before* the
spawn; `forget_status` after any op the docker runs itself); `status`/`branches`/`stash-list` open
with `Repo::open_without_log` (never reads `commits.log`; read-only — `commits` is empty, so every
write refuses); and `refresh()` returns early when the docker isn't visible.
On the frontend, three memo dep arrays are deliberately *narrower* than the values they close over
(`ArtDiffView`'s composite layer, `ArtCanvas`'s `compositeSvg`, `LayerStackPanel`'s
`compositeThumb`) — streamed layers reallocate `diff`/`diff.layers` every arrival while the fields
those memos actually read never change, and depending on the whole object rebuilt multi-MB SVG
strings per layer. Don't "fix" them back to exhaustive deps. See
[`docs/cpu-headroom.md`](docs/cpu-headroom.md) and [`docs/performance.md`](docs/performance.md).

Deeper docs live in [`docs/`](docs/README.md) (index there): frontend and backend architecture
(the latter has the full Tauri command and `kvc` CLI reference), file tracking & version control,
per-document tracking, one page per feature ([layer staging](docs/layer-staging.md),
[stashes](docs/stashes.md), [backup & restore](docs/backup-and-restore.md), the
[Version Map](docs/version-map.md), the [visual diff viewer](docs/visual-diff-viewer.md), the
[welcome & tour](docs/onboarding-and-tour.md)), [data integrity](docs/data-integrity.md),
[performance](docs/performance.md) (why the `.kra` diff path is fast: staged/streamed loading, rayon
parallelism, the `cache/` raster cache, raster downscaling, and the dev/release build profile),
[CPU headroom](docs/cpu-headroom.md), the [performance report](docs/performance-report.md) (the
**Performance** tab: client-side operation timing + per-version storage-saved-vs-full-copy metrics),
and the [project history](docs/history/README.md) (one era per file, plus a release-tag table).
Site copy for the marketing site (`kvc-site`) lives in `content/` (`SITE_CONTENT.md`,
`SITE_CONTENT_GETTING_STARTED.md`, `KRITA_PLUGIN.md`) alongside `RELEASE_NOTES.md` (the source of
the GitHub release bodies) and `PERFORMANCE_AUDIT.md`; keep it in step with the app when behavior
changes. `content/` is **gitignored** (moved out of git in `af689cd`), so it has no history and no
backup, and tracked docs must not link into it (GitHub would 404). The project is GPL-3.0 (`LICENSE`, since `e2cfae9`).

## Conventions

Deliberate simplifications/shortcuts (duplicated data that can't be shared across a build
boundary, a narrower fix than the "proper" one, etc.) get a plain comment at the point of the
shortcut explaining what and why — no `ponytail:`-style tags, not a prose explanation elsewhere.

**Never commit on your own.** An AI agent must ask the user and get explicit approval before every
`git commit` (and before push, amend, or any other history-writing git command). Approval for one
commit does not carry over to the next.

Commit messages: a one-sentence summary title, a blank line, then concise one-sentence bullets
saying what changed. No prose paragraphs.

## Commands

Package manager is npm (`package-lock.json` is present).

- `npm install` — install JS dependencies
- `npm run dev` — start the Vite dev server only (frontend in browser, no Tauri shell)
- `npm run build` — **not just a build**: it runs `prettier --write` over `src/` + `index.html`, `cargo fmt` over `src-tauri/`, then `tsc`, then `node scripts/checkVersionMap.mjs` (pins the Version Map's `bendFraction` geometry), then `vite build` to `dist/`. The first two rewrite source files, so don't run it with a diff you aren't ready to have reformatted — use `npx tsc --noEmit` for a bare type-check.
- `npm run format` / `npm run format:check` — Prettier on its own
- `npm run preview` — preview the built frontend
- `npm run screenshots` — boots the browser build headless and shoots its empty states; a smoke test that the frontend compiles and mounts, not a feature tour (there's no backend outside the Tauri shell)
- `npm run tauri dev` — run the full desktop app (spawns the Vite dev server per `beforeDevCommand`, then opens the Tauri/webview window); this is the normal way to run the app end-to-end
- `npm run tauri build` — produce a production desktop bundle (runs `npm run build` first per `beforeBuildCommand`, then compiles the Rust binary and packages installers)

Rust side (run from `src-tauri/`):
- `cargo check` / `cargo build` — compile the Rust backend without going through the Tauri CLI
- `cargo test` — run the Rust tests (engine integration tests in `src-tauri/tests/`). The release
  workflow's `test` job runs these, `tsc --noEmit`, `checkVersionMap.mjs` and the plugin self-check
  before any build; it `vite build`s first because the app binary embeds `dist/` at compile time
- `cargo test --release --test bench -- --ignored --nocapture` — performance baseline
  (`tests/bench.rs`, `#[ignore]`d by default): synthesizes a Krita-scale document and times
  commit/switch/rollback/diff against the <10s target
- `cargo build --release --bin kvc` — build the headless `kvc` companion CLI (below); use
  `--bin krita-vc` (or no flag, since `default-run = "krita-vc"`) for the desktop app itself

Helper scripts (`scripts/`, PowerShell ones are Windows dev-loop only):
- `update-installed-kvc.ps1` — rebuild `kvc` and copy it over the installed
  `%LOCALAPPDATA%\krita-vc\kvc.exe` the Krita docker shells out to, so a backend change reaches
  the plugin without a full `npm run tauri build` + reinstall
- `download-release.ps1 [tag]` — pull a GitHub release's assets into `./download` (gitignored)

## Architecture

This is a Tauri 2 app: a React/TypeScript frontend rendered in a native webview, paired with a Rust backend process.

- **Frontend** (`src/`): standard Vite + React 19 + TypeScript app. Entry point `src/main.tsx` mounts `App.tsx` into `index.html`. Built output goes to `dist/`, which `src-tauri/tauri.conf.json` (`build.frontendDist`) points at for packaged builds.
- **Backend** (`src-tauri/`): Rust crate `krita_vc_lib`. `src-tauri/src/main.rs` is the binary entry point and just calls `krita_vc_lib::run()` defined in `src-tauri/src/lib.rs`, where the `tauri::Builder` is configured, plugins are registered, and Tauri commands are wired up via `invoke_handler(tauri::generate_handler![...])`.
- **`kvc` CLI** (`src-tauri/src/bin/kvc.rs`): a second, Tauri-free binary target over the same `krita_vc_lib` engine (the crate builds `rlib` for exactly this). Ten subcommands (`status`, `commit`, `branches`, `switch`, `create-branch`, `discard`, `stash`, `stash-pop`, `stash-list`, `check`) taking `--repo <path to a .kra>` plus scalars (the flag name is unchanged — the plugin passes whatever it has, and the engine resolves the store from the document path), each printing one JSON object to stdout (or `{"error": "..."}` to stderr, non-zero exit — a panic is caught in `main` (`catch_unwind` + a silenced panic hook) and reported as `{"error":...}` JSON too, since the plugin parses stdout/stderr as JSON and a bare Rust backtrace would break it). The optional file-subset flag (`--paths` on `commit`/`discard`/`stash`) is a **JSON array** — the hand-rolled parser is a map, so a repeated flag would overwrite, and paths can contain commas; omitting it means "everything". Every mutating subcommand takes a real OS-level advisory lock (`<store>/kvc.lock`, `File::try_lock` — `LockFileEx`/`flock`, released automatically by the OS when the process's handle closes, even on a crash — tagged via a `kvc.lock.info` sidecar with a present-participle label like `"switching branches"` so a caller blocked by `KvcError::Locked` sees what's holding it and for how long) so it can't race a concurrent desktop-app write — the engine itself has no locking; reads (`status`, `branches`, `stash-list`, `check`) take none, so the plugin's 1.5s poll never contends. `status` carries a `stashes` count so that poll needn't spawn a third process, plus the tracked `document` and its `store` path (what the docker stats to skip the spawn). The **no-args usage line is load-bearing**: the plugin's "Locate kvc…" picker identifies the binary by its literal `"usage: kvc"` prefix, so widen the command list freely but never change that prefix. `stash-list` reuses `commands::stash_dtos` for its **newest-first** order, which "bring back latest" depends on. Contract tests: `src-tauri/tests/kvc_cli.rs` (spawns the real binary). Two `[[bin]]` targets means bare `cargo run` is ambiguous without `Cargo.toml`'s `default-run = "krita-vc"`.
- **Krita plugin** (`krita-plugin/`, kept out of the npm/Cargo build): a PyKrita "Version Control" docker — commit, discard, set-aside/bring-back, save-and-rescan (⟳), and branch switch/create from inside Krita, via `kvc_client.py` shelling out to the `kvc` CLI above (the old one-tap "⚡ Checkpoint" button was removed in `af689cd`). It scopes to the **active document**: `find_doc` replaced the old `find_repo` (which walked up looking for a `.kvc/` directory) and `is_tracked_document` replaced `in_repo` (a folder-prefix test that would have said yes to a *neighbouring* artwork — a different history entirely). Known gap: `find_doc` still requires a `.kvc/` folder beside the document, which a custom store root never creates, so the docker reports such an artwork as untracked; the fix is to ask `kvc` instead. Every installer ships `kvc` beside the app (`kvc.exe`, `/usr/bin/kvc`, `Contents/MacOS/kvc`), and `get_binary_path` auto-finds it on `PATH` and at `%LOCALAPPDATA%\krita-vc\kvc.exe` or `%PROGRAMFILES%\krita-vc\kvc.exe`; the release's `kritavc-plugin.zip` holds only the plugin. Deliberately does not do tracking setup, history browsing/restore, undo, branch merge/delete, or anything remote — those stay desktop-app-only. The engine only sees the disk, Krita's canvas only memory, so the docker moves both ways and **both directions are load-bearing**:
  - **memory → disk** (`_save_tracked`, the tracked `.kra` when modified — `.kra` only, since Krita may raise an export dialog on a `.png` and hang the UI thread it's saving on). Driven by focus entering the docker (`QApplication.focusChanged` — not an event filter; focus lands on child widgets and `FocusIn` won't reach the dock), the ⟳ button, `_commit_with_message` and `_on_set_aside` (the ⋮ button takes no focus, so set-aside can't rely on the focus hook). Status-line messages go through `_notify`/`_show_error`, which hold them for `NOTICE_MS` against the poll's `_show_state` — without that every result was overwritten by the next `refresh()`. Two traps: commit **must `refresh()` between the save and `_selected_paths()`** or it skips the very work just written (a doc clean *before* the save isn't in `_shown_paths`/`checked`); and `_save_tracked` sets `busy` because `doc.save()` spins the event loop, which would let the 1.5s poll `kvc status` a half-written `.kra`.
  - **disk → memory** (`_rebuild_docs`, wrapping switch/discard/stash/pop). Refuses while any open doc is unsaved, then **closes and reopens** each doc whose file changed (mtime/size snapshot — `switch` doesn't report what it rewrote). Drop the reopen and Krita keeps serving the pre-op copy, so the next Ctrl+S silently reverts the operation; drop the refusal and that reopen eats real work — the engine's dirty-tree guard never sees Krita's memory. The reopen sits in a `finally`: a two-step op ("set aside & switch") can fail after its first step rewrote the file, and the error still propagates after the reopen (`test_kvc_client.py` pins it against stub Qt modules).

  Consequence to preserve: auto-save makes that refusal rare, so **Discard's confirm is the only thing standing between the artist and losing saved-but-uncommitted work** — saving isn't committing, and the reopen takes the undo history too. Also: checkbox state lives in `VcDocker.checked`, **not** the widget (the poll rebuilds the list and would wipe a tick mid-edit; the rebuild is skipped when the path list is unchanged). `kvc_client.py` blocks the UI thread by design (see its header) — except the **commit**, which the docker runs through `QProcess` (`_run_kvc_async`, argv from the shared `kvc_client.commit_args`) under its busy state, because `subprocess.run` froze Krita for the whole commit (~3 s at 105 MB); the other writes stay synchronous since the document must be reopened after them anyway. See [`krita-plugin/README.md`](krita-plugin/README.md).
- **Frontend ↔ backend IPC**: Rust functions annotated `#[tauri::command]` (all 42 live in `commands.rs`, e.g. `list_commits`) are exposed to the frontend and called via `invoke("command_name", { args })` from `@tauri-apps/api/core`. New backend functionality should be added as a `#[tauri::command]` in `commands.rs` and registered in `lib.rs`'s `generate_handler!`. The full list is in [`docs/backend-architecture.md`](docs/backend-architecture.md#tauri-command-reference).
- **Permissions/capabilities**: `src-tauri/capabilities/default.json` declares which Tauri permissions (e.g. `core:default`, `dialog:default`) the main window is allowed to use. Any new Tauri plugin or privileged API needs its permission added here or the call will be rejected at runtime.
- **Dev server coupling**: `vite.config.ts` hardcodes port `1420` (`strictPort: true`) and `src-tauri/tauri.conf.json`'s `build.devUrl` points at `http://localhost:1420`. These must stay in sync — Tauri's dev shell loads the app from that fixed URL. `src-tauri/` is excluded from Vite's file watcher.
- **App identity/config**: window size, app identifier (`com.zeru-sakamoto.krita-vc`), and bundle/icon settings live in `src-tauri/tauri.conf.json`.
- **Discord status** (`src-tauri/src/discord.rs`, desktop-only): an opt-in "Playing Krita Version Control" status, off by default (Settings → Appearance, `src/lib/discordPresence.tsx`) because it's the one thing that lets anything about the user leave the machine. Local IPC to the running Discord client on its own thread, since every call blocks. It sends only the app's logo (`LOGO_ASSET`, the Discord application icon's CDN URL; the app has no Art Assets, so update the URL's hash if the icon is ever replaced) and a launch-time timer, never an artwork name. `publish` reads Discord's reply after each `set_activity` (the crate doesn't), or replies pile up in the pipe across the 30 s refreshes.
- **Single instance**: `tauri-plugin-single-instance` is registered first in `lib.rs` (desktop targets only). A second launch exits at once and the running app unminimizes, shows and focuses its `main` window; the identifier above is what the plugin keys on.

Recommended editor setup (from README): VS Code with the Tauri and rust-analyzer extensions (already listed in `.vscode/extensions.json`).

## Frontend architecture (`src/`)

Backend-driven UI; design is specified in `DESIGN.md` and tokens are mapped into Tailwind v4
`@theme` in `src/styles/global.css` (utilities like `bg-surface-2`, `text-text-muted`,
`rounded-panel`). Domain types live in `src/types.ts`; data hooks in `src/lib/repoData.ts`
(commits, branches, diffs, streamed layers — keyed by repo path + `refreshNonce`); cross-cutting
presentation helpers in `src/lib/` (`format.ts` timestamps, `friendly.ts` artist-friendly labels,
`artistMode.tsx` the global toggle context, `repository.tsx` the selected-repository context,
`useResize.ts` the shared drag-resize hook, `useZoomPan.ts` the diff viewer's wheel-zoom/pan,
`graph.ts` history-graph lane layout, `versionMap.ts` the Version Map's lane/column layout,
`svgArt.ts` SVG layer compositing, `tauri.ts` the `inTauri()` shell check the browser-preview
fallbacks branch on, `theme.tsx` the theme picker + `data-theme` stamp, and `perf.ts` — the
Performance tab's client-side operation timing, measured as the `invoke` round-trip (what the
user actually waits through) and stored in the artwork's own store as `<store>/timings.json`
(`timings.rs`, `record_timings`/`read_timings`; newest 100 compares and newest 100 of the rest,
capped separately because the Version Map's compares otherwise pushed every save time out), so
timings move with the history through a folder move or a backup — they used to sit in
`localStorage` keyed by path and were lost on both; `useTimings` carries any still there into the
store once. Each version's own save time is additionally in its record, `Commit::duration_ms`
(stamped by `commit_selected` after `Repo::flush_chains` writes the shards early, so the kvc CLI's
saves get one too), surfaced as `VersionRow.saveMs` and preferred by the card).

- **Shell** (`src/components/shell/`): `AppShell.tsx` splits on the selected repository — a
  welcome state when none is selected (fresh install), else `RepoShell` owns layout + view state
  and wires a top bar plus four zones — `TopBar` (repository switcher) above `ActivityBar`
  (changes/history/branches/performance, plus a gear opening `SettingsModal`) | `Sidebar` (resizable, content switches on the active view) |
  `MainPanel` (diff) | `Inspector` (commit metadata) — plus `StatusBar`. `BusyOverlay.tsx` is a
  full-screen, non-dismissible block rendered by `AppShell` alongside the shell (not inside it)
  during any write op (commit, branch switch/merge/create/delete, rollback, undo, cleanup),
  driven by `busyMessage` on the repository context — stops a stray click racing a file rewrite.
  `SettingsModal`, `RestoreModal`, `OnboardingOverlay` and `TourOverlay` load on first use
  (`React.lazy` + `Suspense fallback={null}`; the two overlays now mount only while active) — all
  rare, and it took the startup chunk from 721 to 667 kB. `useStorageStats` is hoisted into
  `RepoShell` to keep its answer across view switches but **fetches only while the Performance
  view shows**, and only when path/nonce moved since its answer (`repo_storage_stats` is
  `run_heavy`; a version records its own `storedBytes` at commit, so the report is a sum over the
  log — 27 s → 34 ms at 200 versions of a 45,000-tile painting — and only pre-field versions
  replay manifests).
  `TopBar` doubles as a **custom title bar** (`src-tauri/tauri.conf.json`'s window has
  `decorations: false` by default): when the Settings "Custom title bar" toggle
  (`lib/windowChrome.tsx`, `WindowChromeProvider`/`useWindowChrome`, default on) is active and
  the app is running in the Tauri shell, `TopBar` carries `data-tauri-drag-region` and
  right-aligned minimize/maximize/close buttons (`@tauri-apps/api/window`'s `getCurrentWindow()`);
  toggling the preference calls `setDecorations` live, so switching back to the OS-native frame
  needs no restart. Off, or in browser preview, `TopBar` renders exactly as before.
- **Artworks** (`src/lib/repository.tsx`): the selected unit is **one `.kra` the user chose to
  track** (local-only — no remotes). The `TopBar` switcher selects among them; the list + selected
  id persist to `localStorage` (`current` is null until the user adds one), and `Repository.id` is
  the document's path — which is why all ~40 Tauri commands took a per-document model with **zero
  signature changes**. In the desktop shell "Track an artwork…" opens a native *file* picker
  filtered to `.kra` (`tauri-plugin-dialog`) and creates its store (`init_repository`). There is no
  "create repository" flow: you can't create an artwork from the VCS, only start tracking one
  Krita already made. `removeRepository`'s destructive arm deletes the **history**, never the
  `.kra`. The context and type are still named `Repository` — that name is the app-wide contract
  with `repoData.ts` and every panel, and renaming it buys nothing the doc comments don't.
  `isStoreUnreachableError` matches the backend's stable `"history isn't reachable"` prefix, the
  one error that must never be answered with "start tracking?". In a plain browser there is no
  picker and these actions are no-ops.
- **UI primitives** (`src/components/ui/`): `Button.tsx` (`default`/`primary`/`destructive`/`ghost`,
  `sm`/`md`), `IconButton.tsx` (raised tactile chip that sinks on press — *not* the old flat
  no-chrome-until-hover button; see DESIGN.md → Krita Design Influence for why that was reversed),
  `Switch.tsx`, `Slider.tsx`, `Modal.tsx`, `Menu.tsx` (dropdown with outside-click + Esc to close —
  it also exports **`Select`**, the same surface driven by a value instead of by actions, which is
  why there is no `Select.tsx`), `Tooltip.tsx`, `Checkbox.tsx`, `Radio.tsx`. Shared across shell
  and VCS components — **these are the only button and toggle types**; a hand-rolled one is a bug.
  `Tooltip`/`Menu`/`Modal` animate both in and out (`src/lib/useExitTransition.ts`; `Modal`
  unmounts on `transitionend`, and its `footer` is a render prop so a Cancel animates like an
  Escape). Type sizes come from the six `text-*` tokens and icon sizes from `ICON`
  (`src/lib/iconSize.ts`) — an arbitrary `text-[Npx]` or a literal `size={N}` is a bug.
  **Layout shift**: a row whose children appear, vanish or resize takes `ref={shiftLayout}`
  (`src/lib/layoutShift.ts`, a React 19 ref callback with cleanup — no hook), which FLIP-glides
  its direct children with `transform` only (`--ease-in-out`, `--dur-normal`; an appearing child
  fades/scales in). Nested tracked rows are measured as **one system** against the outermost
  one (never composed per level as rigid blocks, which pushed a flush-right button into its
  header's padding whenever a box beside it resized), and a resized item moves by its steadiest
  edge (min of left/right/centre delta). No glide starts outside the outermost tracked row's
  content box, so that row must be the one with the visible edge (why `StatusBar`/`ActivityBar`
  track their `footer`/`nav` too). Rows resized from outside don't animate. `Modal` also eases its
  own **height** when its content changes (`glideHeight`, triggered by body mutations — the
  sanctioned exception to transform-only motion, reasoning in DESIGN.md). See
  DESIGN.md → Motion System → Layout shift.
  Two app-wide pieces live in `src/lib/` rather than here because neither is a control:
  **`toast.tsx`** is a single-slot global toast (`ToastProvider` in `App.tsx`, `useToast().show`;
  a new `show` replaces the old one — a low-frequency manual action like a backup needs a brief
  confirmation, not a notification feed), and **`rightClickGuard.tsx`** suppresses the `mousedown`
  default on non-left clicks over a button, because the browser engages `:active` for *any* button
  and a tactile chip visibly sinking on right-click reads as a dead click; a burst of them nudges
  the user toward left click via that same toast.
- **VCS components** (`src/components/vcs/`): commit cards, the git-style history graph
  (`CommitGraph` + `CommitGraphRail`, lane layout from `lib/graph.ts`; lane colors are a deliberate
  functional exception to the single-accent rule), branch badge, file-status chip, the sidebar
  panels (`ChangesPanel` — **the layers that changed** since the last version, not a file list.
  A store tracks one `.kra`, so a file list would always be one row and staging a subset of a
  one-file working tree means nothing; what the artist wants is what moved in the painting. The
  rows come from `useWorkingDiff`'s existing per-layer `change` — **no new backend command** —
  rolled up so a changed group reads as one row with a "+N inside" count. Each row is a
  **checkbox**: ticking sends its id in `commit_snapshot`'s `layers` and the version saves only
  those layers (`stage::stage_kra` — see the **Layer-subset staging** section below). Three things
  hold it together. The rollup is **exact**, keyed on `LayerDto.topLevelId` (a group's children
  arrive as siblings via `.descendants()`, so `kra::LayerNode.top` now records each layer's
  top-level ancestor) — it used to guess by "changed layers following a changed group", which
  over-counted with several groups and, worse, surfaced a changed layer inside an *unchanged*
  group as its own row whose id nothing could act on; a checkbox has to name the layer that
  actually gets committed. Rows list **top-first**, matching the diff navigator
  (`LayerStackPanel`'s `[...diff.layers].reverse()`) rather than the backend's raw bottom-to-top
  `.kra` stacking order — `layerRows` builds top ids in that raw order (first-seen per group) and
  reverses the result once at the end, so the two panels never disagree about which layer is
  "on top". Everything is **pre-ticked**, so doing nothing saves the whole artwork
  exactly as before and the panel tracks what's been *un*ticked. And changes **outside** the layer
  stack (canvas size, animation, document settings) always ride along — there's no row for them,
  and the copy says so once a selection is partial. So does **layer order**: a partial version keeps
  the working file's stacking order (`stage::plan_pieces`), so a row whose only change is `moved`
  is shown with a checkbox that can't be unticked. `commit_snapshot`'s `paths` arg
  (`commit::commit_selected`) is unrelated and survives for the CLI.
  While a commit is in flight the commit button spins and the `StatusBar` shows a progress
  bar, via the shared `saving`/`scanning` flags on the repository context — `BranchesPanel` is local
  branches with **real actions**: click to switch, hover-row merge/delete with confirm modals
  (the delete affordance is hidden on `main` — the backend also refuses it with `DeleteMain`), a
  "New branch" modal; shared dialogs live in `BranchDialogs.tsx`, and the backend's dirty-tree
  error — matched on its stable `"unsaved changes"` prefix — becomes a friendly save-first prompt
  offering three ways out: save, **set it aside** (stashes everything, then retries the blocked
  switch/merge), or jump to Changes. **Set-aside actions** sit in the `Sidebar` panel-options
  `Menu` as **three divider-separated groups**: undo/discard, then set-aside, then bring-back.
  `Menu` still has no submenus, but gained a `MenuItem.separator` flag (a `border-t` above that
  row) since one `footer` group can only draw one rule and this needs two. Set-aside (one row now
  — with one tracked artwork "staged" and "everything" became the same action) and bring-back are
  both **changes-view only**, since both act on the working tree — History's panel-options menu is
  just undo. `StashScope` kept its parameter but lost its `"staged"` arm, so layer-scoped
  set-aside has somewhere to land.
  Dialogs live in `StashDialogs.tsx` (`SetAsideModal` label prompt, `PickStashModal`,
  `StashConflictModal` + `isStashConflictError`), fed by `useStashes` via `list_stashes`.
  The History sidebar has a live branch-switcher `Menu` (with a
  "New branch…" footer), the graph colors nodes per branch (`branchColorMap` in `lib/graph.ts`,
  current branch = accent) and badges branch tips on their commit cards, and `useBranches` in
  `lib/repoData.ts` feeds it all via `list_branches`), and the diff viewer
  (`DiffView`, `ArtDiffView`, `PaletteDiffView`, `LayerStackPanel`, `ArtCanvas`, `CompareSlider`).
- **Main panel** (`src/components/MainPanel.tsx`): thin wrapper between `AppShell` and `DiffView`;
  handles the empty-state when no commit is selected, and shows an "Analyzing changes…" spinner
  while the diff loads (the `loading` flag from `useCommitDiff`/`useWorkingDiff`).
  **Refreshes don't flash.** A refresh keeps the previous content on screen (stale-while-
  revalidate): `useWorkingDiff` keeps its entries, and `useArtLayers` returns the previous layers
  with `stale: true`, which `ArtDiffView` may use for **pixels only** (`withRasters`) — their
  metadata (`changes`, `prev`, opacity…) can be out of date and must come from the fresh diff.
  Spinners and "Looking at what changed…" wait `useDelayedFlag` (180 ms) so a fast refresh shows
  none, and a refresh that returns identical data (`sameValue`) keeps the old objects so memoized
  consumers see no change.
- **Diff viewer** — `DiffView` routes each `DiffEntry` by `kind`: art (`.kra`) files render as a
  **visual layer diff** (`ArtDiffView` → `LayerStackPanel` + `ArtCanvas`/`CompareSlider`) inside a
  **drag-resizable region** (vertical handle on its bottom edge; height persisted via `useResize`,
  content scrolls when shrunk). Real `.kra` diffs load in two stages so the panel appears
  immediately: `commit_diff` (`useCommitDiff`) supplies the capped composite + layer metadata,
  then the heavy per-layer rasters stream in via `useArtLayers` → `commit_layers`/
  `working_layers`, one `Channel` message per finished layer (merged into `effectiveDiff` by id
  as each lands; pending layers show spinner thumbs plus the "Loading layers…" indicator). Each
  layer's raster comes as SVG `<image>` markup so the SVG-compositing viewer is unchanged, and
  the Composite view uses the `.kra`'s `mergedimage.png` (downscaled to the raster cap via an
  area-average box filter — `raster::box_downscale`, premultiplied-alpha; sharper than the old
  nearest-neighbour under the viewer's zoom). A layer's pixels are accumulated **straight into the
  capped size** (`raster::rasterize_tiles`: the premultiplied box sums from the tiles directly, bit
  for bit what full canvas + `cap_rgba` gave — a unit test pins it — so no `w×h×4` canvas exists,
  278 MB per 600 dpi A3 layer; off-grid/overlapping tiles and within-cap layers take the canvas
  path). Capped PNGs are cached content-addressed in `cache/` (keys carry a `box1` filter-version
  token), so repeat views skip rasterization; a **hit is a `stat`** (`raster::cached_url`, LRU touch
  at most once a day; an entry pruned before its data-URL read is a miss, never an empty image), only
  callers that need pixels read the file (`LayerRaster::png`). Each layer
  raster gets a **128 px thumbnail** beside it (`raster::thumb_png`, `LayerDto.beforeThumb`/
  `afterThumb`) that `LayerStackPanel`'s 36×28 rows use instead of decoding the 2048 px raster; a
  raster cached before thumbnails gets one made on its next serve. A change mask carries its
  outline + normalized bbox in PNG `tEXt` chunks (`raster::mask_meta`), so a hit never decodes or
  retraces it. A Changes refresh parses the working file **once** (`commands::parsed_working`,
  keyed path+size+mtime+`lowMemoryDiff`: `working_diff` keeps its parse, `working_layers` takes and
  drops it, and one nothing takes expires after `WORKING_PARSE_TTL`, 10 s).
  The viewer has **shared zoom/pan** (`useZoomPan`, wheel-to-cursor zoom + left-drag/middle-mouse pan)
  applied identically to both side-by-side panes and the swipe slider so before/after and the
  slider divider stay pixel-aligned; zoom/pan and the slider drag are rAF-coalesced (one state
  flush per frame), the canvases and `LayerStackPanel`'s per-layer rows are `React.memo`'d with
  per-layer `compositeSvg` memoization (rebuilding a thumb re-serializes its raster markup), the
  canvas transform wrapper carries `will-change: transform`, and streamed-layer Channel messages
  batch into one state flush per frame — together these keep interaction off the multi-MB
  SVG-string rebuild path. The **change highlight** defaults to a true **changed-pixel** overlay — an accent
  mask (`ArtDiff.diffImage`) plus a hatch pattern and a **dashed outline that hugs the changed
  pixels' silhouette** (`ArtDiff.diffOutline`, a vector path traced by `raster::diff_overlay`/
  `outline_from_grid`), computed in Rust off the before/after composites so it ships with the first
  `commit_diff`; a coarse tile-bbox **region-box** mode (with corner brackets) remains as a fallback.
  The highlight is **per-layer**: the composite fields drive the Composite view, and each **modified**
  layer carries its *own* `diffImage`/`diffOutline`/`regions` on `LayerDto`/`ArtLayer` (Rust
  `commands::layer_diff_overlay` → `raster::diff_overlay_full`, one changed-pixel grid → mask +
  outline + normalized bbox, diffed from the before/after rasters the layer stream already decoded;
  mask cached by both layer raster keys). `ArtDiffView` picks the overlay source from the selection
  and passes `diffImage`/`diffOutline`/`regions` as explicit props into `ArtCanvas`/`CompareSlider`
  (never read off `diff`), so a focused layer shows only its own change and unchanged/added/removed
  layers show none. Which layers *are* `modified` is decided **per matched layer, never per archive
  path**: layers pair by `commands::layer_id` (uuid, name when absent), and the tile comparison
  looks the old side up under that matched layer's own `<image name>/layers/<filename>` — hence the
  `pair` map (new entry path -> old entry path, `""` for no counterpart) that
  `kra::diff_tile_pixels` takes. A layer is `modified` when its `LayerDto.changes` list is non-empty:
  any of `pixels`, `visibility`, `moved`, `opacity`, `blend`, `renamed`, several at once, with the
  old property values in `LayerDto.prev` (the top-level fields are always the new side, which is
  why a visibility toggle used to show only the new state). `moved` comes from
  `commands::moved_layers` (changed group, or outside the longest in-order run of siblings, so one
  drag flags one layer). Only `pixels` fetches a before raster and a highlight. Tests:
  `tests/layer_props.rs`. **The `pixels` change means a pixel inside the canvas changed**:
  `diff_tile_pixels` uses tile hashes only to pre-filter, then decodes the differing tiles and
  compares pixels within the canvas (missing tile = `.defaultpixel`), because byte-level comparison
  flagged off-canvas tiles, transparent tiles appearing and re-encoded tiles as edits with nothing to
  show. Layer masks have no threshold (`raster::LAYER_DIFF_THRESHOLD`, own cache key
  `kra::layer_diff_cache_key`), and every region (per layer and composite) comes from the
  full-resolution boxes grown by `kra::region_with_min_size`, never from the downscaled mask, so a
  modified layer always has a visible region. Regression tests: `tests/diff_visibility.rs`; story:
  `docs/history/15-bugs-found-in-evaluation-testing.md`. Krita renumbers `layerN` whenever the stack changes, so pairing
  by path made every layer above an inserted one report `modified` with byte-identical tiles — in
  the diff navigator *and* the Changes panel, whose rows roll up this same `change`. Same class of
  bug `merge.rs` avoids by collecting data files filename-independently. **Region boxes are
  normalized 0..1** of the viewBox (composite tile-bbox and per-layer alike) — `boxOverlay` scales
  by width/height, so a region must not be pre-scaled to
  pixels or it overflows past the canvas' bottom-right. Palettes have `kind: "palette"` and always
  render as **color swatches** (`PaletteDiffView`) — the first palette is embedded in the art diff's
  `LayerStackPanel` navigator (standalone palette files aren't tracked, so every palette entry is an
  embedded one). This route is **not**
  Artist Mode gated. The swatch diff is computed **in the backend** (`src-tauri/src/palette.rs`):
  each format is parsed to a flat list of named sRGB swatches (`.gpl` text, `.kpl` = zip +
  `colorset.xml` via roxmltree, `.aco`/`.ase` = hand-rolled big-endian binary readers), then
  `palette::diff` matches swatches by name (recolor = "modified", not remove+add). A `.kra` diff
  emits a `Palette` entry per **embedded document palette** that changed — Krita stores document
  palettes as `.kpl` blobs under `<image>/palettes/` inside the archive; `commands::kra_palette_dtos`
  enumerates them via `KraSource::palette_entry_names`, skips unchanged ones by content hash, and
  runs them through `commands::palette_dto_from` (so one `.kra` yields its `Art` entry plus
  zero-or-more `Palette` entries, keyed `<kra>::<palette-file>`; one that parses on neither side is
  left out). The only `kind: "text"` entries left are a deleted `.kra` or one that couldn't be
  rasterized, and they render as `FriendlyFileDiff` (one-line summary) in both modes — the backend
  sends no lines, so the Artist-Mode-off `DiffFileBlock` only ever drew an empty list and was
  deleted, along with every backend `file:` stream path (`store_change`, `bytes_of`,
  `file_at_commit`, GC, the standalone-palette arm of `diff_entry`). Layer
  imagery is composited from **inline SVG markup strings** (`src/lib/svgArt.ts` — `layersBody`/
  `wrapSvg`/`compositeSvg`), which is how the backend's base64-PNG rasters render with no raster
  pipeline in the viewer. See [`docs/visual-diff-viewer.md`](docs/visual-diff-viewer.md).
- **Version Map** (`src/components/vcs/VersionMapPanel.tsx` + `VersionNode.tsx`) — the **default**
  view, and the visual replacement for the History graph. This branch's line of versions on a
  **pannable, zoomable canvas**, laid out **left→right oldest first** along a spine, one node per
  commit: the version's **after-composite** on top, a connector dot the spine runs through, then
  the caption and a two-column grid of **chips for the layers that changed** (layer-type icon from
  the new `friendly.ts` `layerTypeIcon()` + an A/M/D glyph in `FileStatusChip`'s icon-and-color
  vocabulary). On the Map tab it owns the whole well — **no Sidebar, no Inspector**; the node *is*
  the metadata. (The Performance tab is the one place it shares the well with a Sidebar — see
  below.) Clicking one opens the full `MainPanel`/`DiffView` in place (back button; a `Menu`
  file-picker in the header for a multi-file version), alongside its own toggleable **Inspector**
  (open by default, same restore action and "Selected" section as the legacy view — hidden/shown
  with the same `SidebarSimple` icon-button pattern `AppShell` uses, but tracked in
  `CommitDrilldown`'s own local state rather than shared with the legacy layout's). The map's
  "no Inspector" only describes the un-opened canvas.
  By default only the current branch is drawn, which is free: `list_commits` is already scoped to
  the current branch tip. A header toggle (`GitBranch` icon, shown only when another branch
  exists) switches to **all branches on their own lanes**; it defaults **off**, persists to
  `localStorage` (`krita-vc:map-show-all`), and is deliberately plain component state rather than
  another app-wide context — it is map-local, not a global preference. On, the panel makes its
  *own* `useCommits(repoPath, nonce, true)` call for the wider `allBranches` scope; off, the path
  it passes is `""`, which `useCommits` short-circuits, so the off state costs nothing and draws
  exactly the commits the shell already loaded. **The map also acts on branches**, via a floating
  `MapActionBar` (a React Flow `<Panel position="top-left">`, clear of the bottom-right minimap;
  `nopan`, same reason `VersionNode`'s thumbnail carries it). It's one `Menu`, whose `selected` /
  `detail` / hover-revealed `action` / `footer` slots are already the legacy Branches panel's row
  model, so switch/merge/delete/create need no new primitive. Alongside it sits the one action
  only the map can offer: **"Start a line here"** enters a **pick mode** where the next node click
  forks a branch at that version (`create_branch_at`, which had been written, tested and
  unreachable — nothing else in the app is a version picker). Pick mode is one boolean and
  **`VersionNode` knows nothing about it**: the node calls whatever it was handed as `data.onOpen`,
  so the panel just swaps the callback (`picking ? onPick : onOpen`). Escape and Cancel both leave
  it. All three branch call sites — this bar, the legacy `BranchesPanel`, and the History sidebar's
  branch switcher — share **`useBranchActions`** (`src/components/vcs/useBranchActions.tsx`), a hook
  returning `{ run, error, switchTo, askMerge, askDelete, askCreate, dialogs }`: the dirty-tree
  error router (`"unsaved changes"` → `SaveFirstModal` → set-aside-and-**retry the blocked action**)
  plus every confirm dialog as one node. It's in its own file, not `BranchDialogs.tsx`, because it
  needs `SetAsideModal` and `StashDialogs` already imports `errorText` from `BranchDialogs` — that
  would close an import cycle.
  Built on **React Flow** (`@xyflow/react`), the one framework-scale frontend dependency in the
  app — chosen over the in-repo `useZoomPan` because the branch phase needs edge routing, a
  minimap and fit-view over a real graph, which is most of what React Flow is. It costs ~60 KB gz.
  **The version is pinned exactly (`12.10.2`, no caret)**: `12.11.4` ships a broken pairing —
  `@xyflow/react` imports `handleAttributionWarning` from `@xyflow/system@0.0.80`, which doesn't
  export it, and Vite's dep optimizer dies on it. Re-test before widening the range.
  Load-bearing details:
  - Node positions are **computed** from the commit graph and `nodesDraggable={false}` — history
    is not a mood board, so nothing is persisted and a new commit can never leave the layout stale.
    `NODE_PITCH`/`LANE_PITCH` are the layout constants. The lane/column assignment itself is a
    pure function in **`src/lib/versionMap.ts`** (`buildVersionMap`), deliberately *not* in
    `lib/graph.ts` — `buildGraph` lays a DAG out vertically for the legacy rail, where a lane is
    an x column; here a lane is a y offset. Both agree lane 0 is the mainline. Three rules carry
    it: **lane 0 is the trunk's first-parent spine** walked back from `main`'s tip (*not* the
    commits stamped with its name — after a merge the folded-in commits still carry *their* branch
    and belong on a side lane). Anchoring on `main` rather than on the branch you're standing on
    is load-bearing and was a real bug: lane 0 used to follow *your* branch, so a fork off main
    drew as one straight line, and main's next commit — same generation depth, so the same column
    — got shunted onto a side lane by the collision guard. **The trunk must not move when you
    switch branches.** `main`'s tip isn't always in the drawn set (with "show all lines" off,
    `list_commits` is scoped to *your* tip), so the anchor falls back to the newest drawn commit
    stamped `main`, then to the current tip. Everything else groups by `commit.branch` into lanes
    1.. in order of first appearance (a lane is identity, not a screen row: `versionMap.ts`'s
    `packRows` lets lanes whose reach, fork and merge columns included, never overlaps share a
    row, so a connector's fork direction is read from rows, never lane numbers); and
    **column = generation depth**
    (`1 + max(depth(parents))`), so parallel work on
    two branches lines up in the same column instead of leaving chronological gaps and a merge
    lands one column past the deeper parent. That same depth is the node's **"Version N"** — so
    shared ancestors read the same on every lane, and for a linear history it is identical to
    `friendly.ts`'s positional `versionNumbers()` (which the legacy graph and Inspector still
    use). Two lanes can therefore both show "Version 5"; the lane color and the branch name in the
    caption disambiguate.
  - Edges are derived from `parents`, not from list adjacency, so a merge commit's second parent
    draws its own line.
  - **The spine is one drawing system: SVG edges, dot to dot.** Both of a node's handles sit on
    its **connector dot** (node center, `SPINE_TOP`) rather than on its left/right edges, so a
    single edge path spans the source dot, the gutter and the target dot; React Flow draws edges
    beneath nodes and the dot is opaque, so the line reads as passing through it. This works
    because `@xyflow/system`'s `getHandlePosition` uses the handle's own measured x/y and does
    **not** snap to the node box. It replaced half-width CSS bars drawn inside each node: a
    1.5px box shifted `-translate-y-1/2` lands on a half pixel while an SVG stroke centers on its
    path, so the in-node and gutter runs stepped ~1px at every node edge and could disagree on
    color. Don't reintroduce an in-node segment.
  - Line color is **opaque** — `color-mix(…, var(--color-bg))`, not `transparent`. Mixing toward
    transparent let two crossing lines composite into a brighter, two-tone band that read as a
    doubled line.
  - A lane-crossing connector's bend goes in the **middle of the gutter next to the end on the
    shallower lane** — so a branch drops out of the spine at the version it started from and
    climbs back in at the version it merges into, never running alongside the spine (the default
    `stepPosition` 0.5 over the whole span does, which is what doubled the line) and never
    descending through the node's caption and chips. That x is picked by solving `stepPosition`
    for it (`versionMap.ts`'s `bendFraction`, checked by `scripts/checkVersionMap.mjs`), with
    `offset` left **small** (`STEP_GAP`). Aiming a gap point *at* the bend instead
    (`offset: NODE_PITCH / 2`, `stepPosition: fork ? 0 : 1`) looked equivalent and wasn't:
    `getSmoothStepPath` drops a gap point only when it lands exactly on the bend, and the measured
    handle x's carry float error, so on the far end it sometimes didn't — the stray point a hair
    from the corner collapsed that corner's radius to ~0 and the connector had one round bend and
    one square one.
  - That connector's stroke is a **gradient** between the two lanes' colors, defined by
    `LaneGradients` in its own zero-size `<svg>` (a `url(#…)` paint reference resolves
    document-wide). It must be `gradientUnits="userSpaceOnUse"` running **purely vertically**
    between the two lanes' spine y values — user space here is React Flow's flow coordinates. That
    confines the transition to the descent, so each horizontal run is exactly its own lane's
    color, which is also what hides the short stretch the connector shares with the spine before
    the bend. An `objectBoundingBox` gradient smears the transition across the whole path and
    tints that shared stretch.
  - Nodes must carry **explicit `width`/`height`** (`NODE_W`/`NODE_H`). React Flow's MiniMap sizes
    from the *user* node object (`getNodeDimensions` reads it, not the measured box), so without
    them it renders completely empty. Real node height varies with the chip count; `NODE_H` is
    nominal and only feeds culling + the minimap.
  - The minimap's **mask and viewport frame are drawn by `MinimapViewport`**, not React Flow,
    which paints both as one evenodd path — so `maskStrokeColor` also strokes the mask's outer
    rectangle (half of it inside the viewBox: a stray accent line down the edge) and the hole's
    corners can't be rounded. The `MiniMap` gets `maskColor="transparent"`/`maskStrokeWidth={0}`
    and the overlay draws an evenodd dim path plus a stroke-only `<rect rx>`. It re-derives React
    Flow's (unexported) minimap geometry, so `MINIMAP_W`/`MINIMAP_H`/`MINIMAP_OFFSET_SCALE` must
    stay exactly what the `MiniMap` is passed, and it's a `Panel` so it lands on the minimap
    pixel-exactly.
  - Wheel **zooms toward the cursor** and drag pans (`zoomOnScroll`, `panOnScroll={false}`) —
    deliberately the same gesture pair as the diff viewer's `useZoomPan`, so the app's two
    canvases don't disagree about what the wheel does.
  - **Branch color**: since lane 0 is the trunk, lane index no longer says where you're standing,
    so the **accent is spent saying it** — `laneColor(lane, currentLane)` returns accent for
    whichever lane the current branch is on (`MapLayout.currentLane`, read off the current tip's
    *placement* rather than a branch-name map, so a branch with no commits of its own still
    resolves to the node it shares), and every other lane cycles a small local palette
    (`BRANCH_LANE_COLORS` in `VersionMapPanel.tsx` — `info-fg`, `success-fg`, `warning-fg`). Same
    idea as `graph.ts`'s `branchColorMap`, but its `LANE_COLORS` stays untouched: positional
    lane-0-is-accent is a fixed convention for the *legacy* History graph. A lane's color paints every node's connector dot
    on it and, mixed 55% toward transparent via `color-mix`, the spine between them; **every**
    branch tip's thumbnail additionally gets a **detached** `outline`/`outline-offset` ring in its
    lane color, distinct from the flush `ring-accent` used for whichever node is open — on *your*
    lane those are now the same colour and only the geometry tells them apart, so don't collapse
    it — plus a
    branch-name chip under its caption. A branch created but not yet committed on shares its
    parent branch's tip node, so it shows up as a second chip there for free.
  - The canvas background is React Flow's `Lines` variant, colored by a `--color-grid` token
    (`src/styles/global.css`) derived from each theme's own background via
    `color-mix(in srgb, var(--color-bg) 88%, var(--color-text-muted))`, so every theme gets a
    barely-visible grid with no per-theme literals; the two light themes override it to
    `--color-border`. **It mixes toward `--color-text-muted`, not toward black** — mixing toward
    black made the grid vanish on True Black, whose `--color-bg` is already `#000` and cannot get
    darker. Any replacement must stay a mix toward a *contrasting* token for the same reason.
    The grid is **nested sub-grids** (`ZoomGrid`): 4×4 subdivision from a 24-unit cell, fixed
    line weight, each tier fading in by its on-screen cell size and strengthening toward a
    major color as finer tiers appear — continuous in the zoom, so zooming reads as stepping out
    of graph paper. A single fixed gap shrank to <5px at minimum zoom and read as a moiré.
    **Every connector dot sits on a grid crossing**: the grid is anchored on a dot via React
    Flow's `offset` (`gridOffset`), and `NODE_PITCH`/`LANE_PITCH`/`BAND_GAP` are whole multiples
    of `GRID_SNAP` (96), the coarsest tier drawn. Keep them multiples or the dots drift off the
    lines (`scripts/checkVersionMap.mjs` hardcodes `NODE_PITCH`, so update it too).
  - Opening a version unmounts the *canvas* (not the panel — see "mounted once" below), which
    would come back at the origin (i.e. scrolled to the *oldest* version). The viewport is stashed
    in a ref on the way out and handed back as `defaultViewport` on the way in.
  - **Zoom LOD**: below `LOD_ZOOM` the caption and chips are dropped. The `useStore` selector
    returns a *boolean*, so a node re-renders only when the threshold is crossed, not per frame.
  - **The pending-version preview.** When the working tree is dirty the map draws one extra,
    non-commit node (`PreviewNode` in `VersionNode.tsx`, node type `preview`) one column past the
    end of the current lane: a dashed empty frame where the composite would go, a **hollow**
    connector dot, `Version N+1 · not saved yet`, the branch chip, and a single dashed
    "Unsaved changes" chip — reached by a dashed edge off the tip. Clicking it jumps to Changes.
    There is exactly **one** of these and it only ever sits on the current lane: there is one
    working tree, so a per-branch preview would be a fiction the backend can't back. It shows no
    composite and no per-layer chips deliberately — both need `working_diff`, which is `run_heavy`,
    uncached, and (because the map is mounted for the shell's lifetime, below) would refire on
    every `refreshNonce` bump in every view; the dirty flag instead comes from the shell's single
    `scan_repository`, which is one `stat` (plus one read per save, see `worktree.json`). That scan is **hoisted into `RepoShell`** and passed to
    both `Sidebar` and the map — `Sidebar` isn't mounted in map view, and a second
    `useWorkingChanges` in the always-mounted map would rescan everywhere and race the one
    `setScanning` boolean. It counts as a map citizen for fit-view, the minimap (so its `data`
    must carry a `laneColor` like any node) and "jump to latest", but **not** for pick mode: its
    callback is always `onShowChanges`, never the panel's `onNodeClick`, so it can't be forked
    from — the `picking` flag only dims it. Its column is the lane's **last** column + 1, not the
    tip's, since `buildVersionMap`'s collision guard can shift a node right of its depth.
  - **Mounted once, for the shell's lifetime.** `AppShell` renders exactly one
    `VersionMapPanel` and toggles a `hidden` class on its wrapper rather than conditionally
    mounting it per view — it used to have two separate JSX call sites (one for the Map tab, one
    for Performance), each remounting the whole `ReactFlowProvider` on every switch away. The
    wrapper's `showMap` flag covers both the Map tab and Performance-without-Legacy (below);
    everywhere else the panel is present but `display: none`. Losing the mount would silently
    reset both the panned/zoomed viewport and the open-drilldown `openId` on every tab switch,
    since neither lives in anything React Flow itself persists — both are local `VersionMap`
    state.
  **It adds no backend command.** A node calls the same `useCommitDiff` → `commit_diff` the diff
  viewer does, which already returns exactly what a node needs (`afterImage` = the capped,
  content-addressed `mergedimage.png` as a `kvcimg://` URL, plus `layers[]` with `change`/
  `layerType`) and *not* the expensive per-layer rasters (`with_rasters = false`). So opening a
  node's drilldown is a `diffCache` hit (300 entries), not a second round trip, and a drilldown
  opened while the node's own call is still in flight shares it (`diffInflight`). `commit_diff` is
  `run_heavy` (2 concurrent) and on a cold cache also builds a changed-pixel mask the node discards
  (warm, the mask's outline/bbox come from its PNG text chunks, no decode), so the count of heavy
  calls is bounded by `onlyRenderVisibleElements` — an off-viewport node isn't mounted, so it
  never fetches. Neighbouring nodes share parsed manifests through `kra::load_manifest`'s cache,
  and a diff loads its parent's manifest once for both the art and palette diffs (`art_diff_dto`
  takes `old_manifest`): a warm node on a 200-version history went 1.13 s → 0.35 s. If that stops
  being enough the upgrade is a dedicated `commit_thumbnails(path, ids)`; don't reach for it before
  then.
  The old **History** and **Branches** tabs are still there but hidden behind Settings →
  Appearance → **"Legacy version history"** (`lib/legacyHistory.tsx`, same context-plus-
  `localStorage` shape as Artist Mode, default **off**). `ActivityBar` filters those two items on
  it and `RepoShell` snaps back to the map if the toggle goes off while you're standing on one, so
  you can't be stranded on a view with no icon. `CommitGraph`/`BranchesPanel`/`lib/graph.ts` are
  untouched — branch create/switch/merge/delete still live only in the Branches panel. The
  **Performance** tab (`PerformancePanel`, always visible — not legacy-gated) rides the same
  toggle: with Legacy off there's no commit selection left to drive a diff viewer, so `AppShell`'s
  `perfShowsMap` flag (`activeView === "performance" && !legacy`) shows the map beside the stats
  sidebar instead of `MainPanel`+`Inspector`, reusing the same persistent `VersionMapPanel`
  instance (see "mounted once" above). Legacy on restores the old diff-viewer layout there,
  unchanged.
- **Artist Mode** — a global toggle (default on) that swaps technical strings for plain-language
  labels app-wide: friendly diffs, `Version N` instead of hashes, asset names instead of file
  paths, words+icons instead of `M/A/D`. State + persistence in `src/lib/artistMode.tsx`
  (`useArtistMode()`); label helpers in `src/lib/friendly.ts`. The audience is artists, so prefer
  friendly labels over git/code jargon in new UI, and gate any unavoidable technical detail behind
  Artist Mode being off. See [`docs/frontend-architecture.md`](docs/frontend-architecture.md#artist-mode).
- **First-launch interview** — `src/lib/onboarding.tsx` + `shell/OnboardingOverlay.tsx`: a
  full-window two-step welcome (name with a "nothing leaves this computer" note, then theme
  preview cards), gated on `krita-vc:onboarding-completed`; pre-existing installs skip it if the
  tour flag or a **non-empty** author name exists (`AuthorNameProvider` writes `""` on mount, so
  key presence means nothing). Answers save live through the existing providers. `RepoShell`
  holds `beginIfFirstTime()` until it's done so the two overlays never stack. Cards paint
  non-active themes via `[data-theme-preview="x"]` selectors added alongside each
  `html[data-theme]` block (plus a preview-only Charcoal copy, since `@theme` can't be
  re-scoped) — only identity tokens follow, so the mock avoids `:root`-derived shadows/overlays.
  Replay: Settings → Appearance. See
  [`docs/onboarding-and-tour.md`](docs/onboarding-and-tour.md#first-launch-welcome).
- **Application tour** — a first-launch, one-time spotlight walkthrough of the shell
  (`src/lib/tour.tsx` `TourProvider`/`useTour`, `src/components/shell/TourOverlay.tsx`), fired via
  `beginIfFirstTime()` (called once from `RepoShell` on mount) and gated on a `localStorage` flag
  (`krita-vc:tour-completed`) — same context-plus-flag pattern as Artist Mode and the custom title
  bar toggle. `TOUR_STEPS` is a linear array (`{tourId, title, body, view?, when?}`); a step with a
  `view` drives `setActiveView` as a side effect so the tour can walk through Changes, the Version
  Map, History, Branches, and Performance without the user switching tabs. **`when` is what keeps
  the list honest**: a step whose target isn't in the DOM makes `TourOverlay` render `null` — no
  card, no Next, no Skip — so the legacy History/Branches steps (`legacy` off by default), the map's
  node/branch/minimap steps (a fresh install has no commits), its "All lines" toggle (needs a second
  branch) and its pending-version preview (needs a dirty tree) are each gated on a
  `TourConditions` predicate. Conditions are reported **live** by `RepoShell`, never snapshotted at
  start: `beginIfFirstTime()` fires from a mount effect while `useCommits`/`useBranches` are still
  in flight, so a snapshot drops every map step on a repo that does have history. The cursor stays
  an index into `TOUR_STEPS` (not the filtered list, which resizes underneath it); `stepIndex`/
  `totalSteps` come from the filtered list so "Step N of M" matches what the user will see.
  Spotlight targets are plain `data-tour-id` attributes (`IconButton`/`MenuItem` both take an
  optional `tourId` prop; a few other targets carry `data-tour-id` directly, including one
  `VersionNode` flagged via `VersionNodeData.tourTarget` — the current branch's tip, the one node
  `jumpToLatest` centres on and `onlyRenderVisibleElements` therefore won't cull) — no ref plumbing.
  The dim-with-a-hole effect is
  four opaque `fixed` bands tiling the viewport around the target rect plus a fifth transparent
  non-interactive div over the hole itself — deliberately not a box-shadow spread or an SVG mask,
  both of which silently failed to paint in this WebView build. Steps that spotlight a row inside
  a `Menu` (panel options, the map action bar's branch list) force it open via a `Menu.forceOpen`
  prop (ORed with the normal click-toggled state so it never fights outside-click/Escape handling),
  since the overlay blocks the real click that would otherwise open it. Measurement retries on rAF
  for ~400ms before giving up — the map is kept mounted under `display: none` and React Flow
  re-measures its nodes a frame or two after it becomes visible — and a target still missing at the
  deadline **steps over in the direction of travel** rather than blanking the overlay; the callout
  is clamped on both axes so a bottom-right target (the minimap) or a tall one (a version card)
  can't push it off screen. `VersionMap` also drops any open drilldown while the tour is active,
  since that unmounts the canvas and every map target on it. Replay anytime via Settings →
  Appearance → "Replay tour" (`restart()`). See
  [`docs/onboarding-and-tour.md`](docs/onboarding-and-tour.md#application-tour).

All data flows through Tauri `invoke` keyed by the selected repository path; the component/prop
boundaries (`Repository`, `DiffEntry`, `Commit` — incl. `parents` lineage — `Branch` incl. `tip`,
`WorkingChange`) are the contract between `src/lib/repoData.ts`/`repository.tsx` and the UI.
