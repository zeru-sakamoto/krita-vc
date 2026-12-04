//! Thin Tauri command wrappers. Heavy I/O and binary diffing run on the blocking pool
//! (`spawn_blocking`) so the webview thread stays responsive; engine errors are flattened
//! to strings for the frontend. DTOs use camelCase to match `src/types.ts`.

use crate::error::{KvcError, Result};
use crate::kra::{self, LayerDiff, LayerNode};
use crate::repo::{Commit, CommittedFile, Config, Repo, RepoLock};
use crate::{commit, scan};
use rayon::prelude::*;
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FileChange {
    pub path: String,
    pub status: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkingChange {
    pub change: FileChange,
    pub staged: bool,
}

/// Run a cheap read off the UI thread, flattening both join and engine errors: history, branches,
/// the shelf, a scan, settings. Deliberately **not** on the CPU-budgeted pool. None of these does
/// parallel work, and at the default budget a 2-core laptop's pool is a single worker: a command
/// holds its worker for the whole closure, so a `list_commits` queued behind any serial stretch
/// of a diff or a commit — reading a file, walking a zip, an fsync — waited it out (1.9 s behind a
/// 2 s one). `repo::hash_bytes`, the one parallel step a scan can reach, stays single-threaded
/// off the pool rather than spill onto rayon's unbudgeted global one.
async fn run<T, F>(f: F) -> std::result::Result<T, String>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T> + Send + 'static,
{
    tauri::async_runtime::spawn_blocking(f)
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())
}

/// For commands that write, or that decode a whole document (diffs, layer streams, the storage
/// report): a slot from the heavy-operation semaphore held for the whole call, on the budgeted pool.
///
/// The `cpu::install` wrap is the *entire* integration point for CPU budgeting: every parallel
/// command funnels through here, and nested `par_iter`s inherit the installing pool, so this one
/// line keeps the engine's parallel work inside its thread budget and at below-normal priority.
async fn run_heavy<T, F>(f: F) -> std::result::Result<T, String>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T> + Send + 'static,
{
    let _permit = crate::cpu::heavy_permit().await;
    tauri::async_runtime::spawn_blocking(move || crate::cpu::install(f))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())
}

/// Call `f`, rechecking `branches.json`'s generation counter (bumped on every write, see
/// `Repo::save`/`Repo::save_branches`) before and after — if it moved, a write landed mid-read
/// and `f`'s result could be a torn snapshot, so retry (bounded). Every attempt still racing is
/// a narrow, benign window (a write mid-read, not corruption — `write_atomic`'s rename is
/// already the atomicity boundary), so the last attempt is returned rather than erroring the UI
/// over it. Only worth wrapping around read commands whose staleness is user-visible (history,
/// diffs, branch list) — the CLI's poll trio (`status`/`branches`/`stash-list`) must stay
/// exactly as cheap as before and never calls this.
fn read_consistent<T>(doc: &Path, f: impl Fn() -> Result<T>) -> Result<T> {
    const MAX_ATTEMPTS: u32 = 3;
    let store = crate::repo::store_dir_for(doc);
    let mut last = None;
    for _ in 0..MAX_ATTEMPTS {
        let before = crate::repo::read_branches_generation(&store).unwrap_or(0);
        let result = f()?;
        let after = crate::repo::read_branches_generation(&store).unwrap_or(0);
        if before == after {
            return Ok(result);
        }
        last = Some(result);
    }
    Ok(last.expect("loop runs MAX_ATTEMPTS >= 1 times"))
}

/// Percent of logical cores the engine may use (10-100). App-global, not per-repo — the
/// frontend persists it and pushes it here on startup and on change.
#[tauri::command]
pub async fn set_cpu_budget(percent: u8) -> std::result::Result<(), String> {
    // Off the async runtime's worker: set_budget spawns one OS thread per budgeted core and
    // holds the pool's write lock while it does. Run inline, that blocking stretch stalls the
    // webview long enough to drop the Settings modal's backdrop-filter for a frame — a visible
    // full-screen dim every time the CPU-budget control changes.
    tauri::async_runtime::spawn_blocking(move || crate::cpu::set_budget(percent))
        .await
        .map_err(|e| e.to_string())
}

/// Show or hide the "Playing Krita Version Control" Discord status. App-global and off by
/// default; the frontend persists the choice and pushes it here on startup and on change.
/// Returns at once: the IPC work happens on `discord.rs`'s own thread.
#[tauri::command]
pub fn set_discord_presence(enabled: bool) {
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    crate::discord::set_enabled(enabled);
    #[cfg(any(target_os = "android", target_os = "ios"))]
    let _ = enabled;
}

// --- kvcimg raster delivery ---------------------------------------------------------------
// Document stores the `kvcimg` URI scheme is allowed to serve from. Only diff commands register
// here, so the scheme can never be steered at an arbitrary path — and even for a registered
// store it serves nothing but `<store>/cache/<hex key>.png`.

static SERVED_REPOS: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<String>>> =
    std::sync::OnceLock::new();

/// Allow the `kvcimg` scheme to serve out of one document's cache. Takes the **store** path,
/// not the document's: `raster::raster_url` hex-encodes the store into the URL (that's the
/// directory actually holding `cache/`), and `serve_raster` looks the decoded value up here.
/// Registering the document path instead would 404 every raster.
fn register_served_repo(path: &str) {
    SERVED_REPOS
        .get_or_init(Default::default)
        .lock()
        .unwrap()
        .insert(path.to_string());
}

fn is_served_repo(path: &str) -> bool {
    SERVED_REPOS
        .get_or_init(Default::default)
        .lock()
        .unwrap()
        .contains(path)
}

fn hex_decode(s: &str) -> Option<Vec<u8>> {
    if s.len() % 2 != 0 || s.is_empty() {
        return None;
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).ok())
        .collect()
}

/// Serve one cached raster for the `kvcimg` scheme: path shape `/<hex repo root>/<key>.png`,
/// where `key` is a hex content hash. Anything malformed, unregistered, or missing is a 404.
pub fn serve_raster(uri: &tauri::http::Uri) -> tauri::http::Response<Vec<u8>> {
    let not_found = || {
        tauri::http::Response::builder()
            .status(404)
            .body(Vec::new())
            .expect("static 404 response")
    };
    let path = uri.path();
    let mut parts = path.trim_start_matches('/').splitn(2, '/');
    let (Some(root_hex), Some(file)) = (parts.next(), parts.next()) else {
        return not_found();
    };
    let Some(key) = file.strip_suffix(".png") else {
        return not_found();
    };
    if key.is_empty() || key.len() > 64 || !key.bytes().all(|b| b.is_ascii_hexdigit()) {
        return not_found();
    }
    let Some(store) = hex_decode(root_hex).and_then(|b| String::from_utf8(b).ok()) else {
        return not_found();
    };
    if !is_served_repo(&store) {
        return not_found();
    }
    let cache_dir = crate::repo::cache_dir(Path::new(&store));
    // cache_read also refreshes the entry's mtime, protecting served images from pruning.
    let Some(png) = crate::raster::cache_read(&cache_dir, key) else {
        return not_found();
    };
    tauri::http::Response::builder()
        .status(200)
        .header("Content-Type", "image/png")
        // Keys are content-addressed and immutable — let the browser cache do the rest.
        .header("Cache-Control", "public, max-age=31536000, immutable")
        .body(png)
        .unwrap_or_else(|_| not_found())
}

/// Start tracking one `.kra`. `path` is the **document**, not a folder — its store is created
/// in the `.kvc/` container beside it (or under the custom store root, if one is set).
#[tauri::command]
pub async fn init_repository(path: String) -> std::result::Result<(), String> {
    run(move || Repo::init(Path::new(&path))).await
}

#[tauri::command]
pub async fn is_repository(path: String) -> std::result::Result<bool, String> {
    run(move || Ok(Repo::is_repo(Path::new(&path)))).await
}

/// Validate the store and load its state (returns nothing — success means it opened).
#[tauri::command]
pub async fn open_repository(path: String) -> std::result::Result<(), String> {
    run(move || Repo::open(Path::new(&path)).map(|_| ())).await
}

/// Stop tracking a document: delete its **store**, preferring the OS Recycle Bin. Returns `true`
/// if the Recycle Bin was used, `false` if it fell back to a permanent delete. The artwork
/// itself is never touched.
#[tauri::command]
pub async fn delete_repository(path: String) -> std::result::Result<bool, String> {
    run(move || {
        let doc = Path::new(&path);
        let _lock = RepoLock::acquire(doc, "removing the version history")?;
        Repo::delete(doc)
    })
    .await
}

/// Where new stores are created. `None`/empty = the default, beside each document. App-global
/// (the `kvc` CLI reads the same file), so it lives outside any one store's `Config`.
#[tauri::command]
pub async fn get_store_root() -> std::result::Result<Option<String>, String> {
    run(move || Ok(crate::repo::custom_store_root().map(|p| p.to_string_lossy().into_owned())))
        .await
}

/// Set or clear the custom store root. Existing stores are **not** moved — this only decides
/// where the next document's store is created, and where documents created under it are looked
/// up, which is why the UI has to say so rather than implying a migration happened.
#[tauri::command]
pub async fn set_store_root(path: Option<String>) -> std::result::Result<(), String> {
    run(move || {
        let p = path.as_deref().map(str::trim).filter(|s| !s.is_empty());
        crate::repo::set_custom_store_root(p.map(Path::new))
    })
    .await
}

/// Zip the given documents (each `.kra` plus its store) into **one** archive at `dest` — a
/// manual, user-triggered backup (see `Repo::export_zip_multi`). Read-only, but each artwork is
/// zipped under its `RepoLock` so a `kvc` write from the Krita docker can't land mid-zip.
/// Independent artworks, so one failing shouldn't abort the rest: failures are collected and
/// returned rather than short-circuiting the batch.
#[tauri::command]
pub async fn export_repositories_zip(
    paths: Vec<String>,
    dest: String,
) -> std::result::Result<Vec<String>, String> {
    run_heavy(move || {
        let paths: Vec<std::path::PathBuf> = paths.iter().map(std::path::PathBuf::from).collect();
        Repo::export_zip_multi(&paths, Path::new(&dest))
    })
    .await
}

/// What's inside a backup archive, so the restore UI can list it and resolve destinations
/// before anything is written. Cheap and read-only.
#[tauri::command]
pub async fn read_backup_manifest(
    archive: String,
) -> std::result::Result<crate::repo::BackupManifest, String> {
    run(move || Repo::read_backup_manifest(Path::new(&archive))).await
}

/// Where each artwork in a backup would land, and what's already sitting there — so the restore
/// UI can show destinations and clashes before anything is written. `fallback_dir` is used only
/// for artworks whose original folder is gone.
#[tauri::command]
pub async fn plan_restore(
    archive: String,
    fallback_dir: Option<String>,
) -> std::result::Result<Vec<crate::repo::RestorePlan>, String> {
    run(move || Repo::plan_restore(Path::new(&archive), fallback_dir.as_deref().map(Path::new)))
        .await
}

/// Both sides of a restore clash. See `compare_restore_versions`.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CompareVersions {
    pub backup: Vec<crate::repo::VersionRow>,
    pub current: Vec<crate::repo::VersionRow>,
}

/// The versions in a backup vs the versions already tracked at the destination — the one thing
/// the artist needs before choosing Replace, which deletes the on-disk history. Both sides come
/// back **newest first** and are scoped to their own branch tip, the same scope `list_commits`
/// uses by default, so "5 here, 8 in the backup" counts the same thing on both sides.
///
/// Read-only and cheap (one zip entry plus `open_light`), so plain `run`, not `run_heavy`.
#[tauri::command]
pub async fn compare_restore_versions(
    archive: String,
    dir: String,
    dest_path: String,
) -> std::result::Result<CompareVersions, String> {
    run(move || {
        let backup = Repo::backup_versions(Path::new(&archive), &dir)?;
        let repo = Repo::open_light(Path::new(&dest_path))?;
        let current = match repo.branches.tip() {
            Some(tip) => {
                let reach = commit::ancestors(&repo.commits, tip);
                repo.commits
                    .iter()
                    .filter(|c| reach.contains(&c.id))
                    .rev()
                    .map(crate::repo::VersionRow::from)
                    .collect()
            }
            None => Vec::new(),
        };
        Ok(CompareVersions { backup, current })
    })
    .await
}

/// Restore artworks out of a backup archive (see `Repo::import_zip`). Each item names an
/// artwork in the archive and the folder to put it in; its **history** goes wherever this
/// machine keeps history — beside the artwork, or under the custom store root — which is
/// re-derived here rather than taken from the archive.
#[tauri::command]
pub async fn import_repository_zip(
    archive: String,
    items: Vec<crate::repo::ImportItem>,
) -> std::result::Result<Vec<crate::repo::ImportResult>, String> {
    run_heavy(move || Repo::import_zip(Path::new(&archive), &items)).await
}

/// Reclaim storage unreachable from any branch tip (orphans from undo, deleted branches).
/// `dry_run` computes the report without touching anything — the UI shows it before asking
/// the user to confirm the real pass.
#[tauri::command]
pub async fn cleanup_repository(
    path: String,
    dry_run: bool,
) -> std::result::Result<crate::gc::GcReport, String> {
    run_heavy(move || {
        let root = Path::new(&path);
        // The real sweep deletes objects; a dry run only reads, so it needn't block writers.
        let _lock = if dry_run {
            None
        } else {
            Some(RepoLock::acquire(root, "cleaning up storage")?)
        };
        let mut repo = Repo::open(root)?;
        crate::gc::collect_garbage(&mut repo, dry_run)
    })
    .await
}

/// Read-only integrity check: missing objects, broken chains, dangling branch tips, unreadable
/// commit-log lines, unparseable packs. Takes no lock — it only reads, like the cleanup dry run.
/// `scrub` (default off) additionally re-hashes every live version's content — IO over the whole
/// store, so it's routed through `run_heavy` same as the rest of check, but only ever runs on
/// explicit request, never from the plugin's poll.
#[tauri::command]
pub async fn check_repository(
    path: String,
    scrub: bool,
) -> std::result::Result<crate::check::CheckReport, String> {
    run_heavy(move || {
        let mut repo = Repo::open(Path::new(&path))?;
        crate::check::check_repository(&mut repo, scrub)
    })
    .await
}

/// The Performance report's operation timings for this artwork, oldest first (`timings.rs`).
#[tauri::command]
pub async fn read_timings(
    path: String,
) -> std::result::Result<Vec<crate::timings::TimingSample>, String> {
    run(move || Ok(crate::timings::read(Path::new(&path)))).await
}

/// Append timing samples to this artwork's store. Plain `run`, not `run_heavy`: a few hundred
/// bytes of JSON must never queue behind the diff it is timing.
#[tauri::command]
pub async fn record_timings(
    path: String,
    samples: Vec<crate::timings::TimingSample>,
) -> std::result::Result<(), String> {
    run(move || crate::timings::record(Path::new(&path), &samples)).await
}

/// Settings knobs a user can see/edit for this repo (cache budget, tile pixel deltas).
#[tauri::command]
pub async fn get_repo_config(path: String) -> std::result::Result<Config, String> {
    run(move || Ok(Repo::open_without_log(Path::new(&path))?.config)).await
}

#[tauri::command]
pub async fn set_repo_config(
    path: String,
    cache_max_bytes: u64,
    tile_pixel_deltas: bool,
    low_memory_diff: bool,
) -> std::result::Result<(), String> {
    run(move || {
        let root = Path::new(&path);
        let _lock = RepoLock::acquire(root, "saving settings")?;
        let mut repo = Repo::open_light(root)?;
        repo.config.cache_max_bytes = cache_max_bytes;
        repo.config.tile_pixel_deltas = tile_pixel_deltas;
        repo.config.low_memory_diff = low_memory_diff;
        repo.save_config()
    })
    .await
}

/// One row of the storage report: what a full copy of version N would have cost, versus what it
/// actually added to the store.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VersionRow {
    /// 1-based version number (commits are stored oldest-first).
    pub version: u32,
    pub commit_id: String,
    pub message: String,
    pub file_count: u32,
    /// Sum of the original (uncompressed) sizes of every file tracked at this version.
    pub original_bytes: u64,
    /// On-disk bytes this version *added* to the store — the objects it was the first to write.
    /// 0 for versions whose objects were all already stored, and for pre-`original_size` history
    /// it may under-count.
    pub stored_bytes: u64,
    /// [`Commit::duration_ms`]: how long the engine took to save this version. `None` for merges,
    /// rollbacks and versions from before it was recorded.
    pub save_ms: Option<u64>,
}

/// Storage the delta store saves versus naively keeping a full copy of every file per version.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StorageStats {
    /// Σ of every version's full-copy cost — the hypothetical "one full copy per version" total.
    pub naive_bytes: u64,
    /// Actual bytes the `.kvc` object + chain store occupies on disk.
    pub actual_bytes: u64,
    /// `naive - actual`, clamped at 0.
    pub saved_bytes: u64,
    pub per_version: Vec<VersionRow>,
}

/// Recursively sum the byte length of every file under `dir` (missing dir -> 0).
fn dir_bytes(dir: &Path) -> u64 {
    let mut total = 0;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else if let Ok(m) = e.metadata() {
                total += m.len();
            }
        }
    }
    total
}

/// Map every stored object name (`<hash>.full` / `<hash>.<base>.patch`) to its on-disk byte size,
/// across both loose objects and pack entries — the size lookup for per-commit attribution.
/// Mirrors GC's object/pack walk (`gc.rs`).
fn object_size_map(repo: &Repo) -> std::collections::HashMap<String, u64> {
    let mut map = std::collections::HashMap::new();
    let objects = repo.objects_dir();
    let pack_dir = crate::delta::pack_dir(&objects);

    // Loose objects (sharded `<xx>/<name>` + legacy flat), skipping the pack subdir.
    let mut stack = vec![objects.clone()];
    while let Some(dir) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
        };
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                if p != pack_dir {
                    stack.push(p);
                }
            } else if let Some(name) = p.file_name().and_then(|n| n.to_str()) {
                if let Ok(m) = e.metadata() {
                    map.insert(name.to_string(), m.len());
                }
            }
        }
    }
    // Packed objects — payload length per entry (pack header/index overhead is left unattributed).
    if let Ok(rd) = std::fs::read_dir(&pack_dir) {
        for e in rd.flatten() {
            let path = e.path();
            if path.extension().is_none_or(|x| x != "pack") {
                continue;
            }
            if let Some(entries) = crate::delta::read_pack_header(&path) {
                for (name, _off, len) in entries {
                    map.insert(name, len as u64);
                }
            }
        }
    }
    map
}

/// The object name a `(stream key, content hash)` pair resolves to, via its chain.
fn object_of(repo: &Repo, key: &str, hash: &str) -> Option<String> {
    // `object_name_of`, not `chain`: this runs once per tile per commit, and cloning the chain
    // here made the storage report scale with (tiles x commits x chain length) allocations.
    repo.chains.object_name_of(key, hash)
}

/// Attribute each stored object's bytes to the **first** of `commits` (oldest-first) that references
/// it, so a version's `stored_bytes` is exactly what it newly added to the store (objects are
/// content-addressed and shared across versions). Best-effort: a manifest that fails to reconstruct
/// still attributes its own object, just not its tile sub-streams.
///
/// Only for versions from before [`Commit::stored_bytes`] was recorded — replaying every manifest
/// is what made this report take 27 s at 200 versions of a 45,000-tile painting. Those versions are
/// always a prefix of the log, so attribution among them needs no later version.
fn stored_bytes_by_commit<'a>(
    repo: &Repo,
    commits: impl Iterator<Item = &'a Commit>,
    size_of: &std::collections::HashMap<String, u64>,
) -> std::collections::HashMap<String, u64> {
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut memo = crate::delta::ReconstructMemo::default();
    let mut out = std::collections::HashMap::new();
    // repo.commits is append order = oldest-first.
    for c in commits {
        let mut refs: Vec<String> = Vec::new();
        for f in &c.files {
            let Some(content) = &f.content else { continue };
            if let Some(o) = object_of(repo, &kra::manifest_stream_key(&f.path), content) {
                refs.push(o);
            }
            if let Ok(manifest) = kra::load_manifest_memo(repo, &f.path, content, &mut memo) {
                for (k, h) in kra::referenced_streams(&f.path, &manifest) {
                    if let Some(o) = object_of(repo, &k, &h) {
                        refs.push(o);
                    }
                }
            }
        }
        let mut stored = 0u64;
        for o in refs {
            if seen.insert(o.clone()) {
                stored += size_of.get(&o).copied().unwrap_or(0);
            }
        }
        out.insert(c.id.clone(), stored);
    }
    out
}

/// Pure storage-report computation (no async, testable): per-version original sizes and per-version
/// store cost vs the store's real on-disk footprint. `original_size` and per-version attribution
/// are effectively forward-only — history from before those existed under-counts.
pub fn compute_storage_stats(repo: &Repo) -> StorageStats {
    let legacy = repo.commits.iter().filter(|c| c.stored_bytes.is_none());
    let replayed = if legacy.clone().next().is_some() {
        stored_bytes_by_commit(repo, legacy, &object_size_map(repo))
    } else {
        Default::default()
    };
    // Each version's tree is its first parent's plus its own `files` (the fold `tree_at_commit`
    // does), and parents always precede children in the log — so one pass builds them all,
    // instead of refolding from the root once per version.
    let mut trees: std::collections::HashMap<&str, std::collections::BTreeMap<&str, u64>> =
        std::collections::HashMap::new();
    let mut per_version = Vec::with_capacity(repo.commits.len());
    for (i, c) in repo.commits.iter().enumerate() {
        let mut tree = c
            .parents
            .first()
            .and_then(|p| trees.get(p.as_str()))
            .cloned()
            .unwrap_or_default();
        for f in &c.files {
            if f.status == "D" {
                tree.remove(f.path.as_str());
            } else {
                tree.insert(f.path.as_str(), f.original_size);
            }
        }
        per_version.push(VersionRow {
            version: (i + 1) as u32,
            commit_id: c.id.clone(),
            message: c.message.clone(),
            file_count: tree.len() as u32,
            original_bytes: tree.values().sum(),
            stored_bytes: c
                .stored_bytes
                .unwrap_or_else(|| replayed.get(&c.id).copied().unwrap_or(0)),
            save_ms: c.duration_ms,
        });
        trees.insert(c.id.as_str(), tree);
    }
    let naive_bytes = per_version.iter().map(|r| r.original_bytes).sum();
    let actual_bytes =
        dir_bytes(&repo.objects_dir()) + dir_bytes(&crate::repo::chains_dir(&repo.store));
    StorageStats {
        naive_bytes,
        actual_bytes,
        saved_bytes: naive_bytes.saturating_sub(actual_bytes),
        per_version,
    }
}

/// Per-version original-size breakdown + the delta store's real footprint, for the
/// Performance report. Heavy: on history from before per-version sizes were recorded it replays
/// every manifest, and two of those must not run side by side.
#[tauri::command]
pub async fn repo_storage_stats(path: String) -> std::result::Result<StorageStats, String> {
    run_heavy(move || Ok(compute_storage_stats(&Repo::open(Path::new(&path))?))).await
}

#[tauri::command]
pub async fn scan_repository(path: String) -> std::result::Result<Vec<WorkingChange>, String> {
    run(move || {
        let repo = Repo::open_without_log(Path::new(&path))?;
        Ok(scan::scan(&repo)?
            .into_iter()
            .map(|(path, status)| WorkingChange {
                change: FileChange { path, status },
                staged: false,
            })
            .collect())
    })
    .await
}

/// Save a version. `paths` restricts it to those relative paths (omitted = everything).
///
/// `layers` restricts it *within* the tracked `.kra` to the top-level layer ids the artist ticked
/// in the Changes panel — the ids are `LayerDto.id`. Omitted/`null` saves the whole artwork, which
/// is the default and the only thing the Krita plugin ever asks for. With a subset, the version
/// stores a synthesized document (`stage::stage_kra`) and the unticked layers stay uncommitted, so
/// the artwork is still dirty afterwards.
#[tauri::command]
pub async fn commit_snapshot(
    path: String,
    message: String,
    author: String,
    paths: Option<Vec<String>>,
    layers: Option<Vec<String>>,
) -> std::result::Result<Commit, String> {
    run_heavy(move || {
        let root = Path::new(&path);
        let _lock = RepoLock::acquire(root, "committing")?;
        let mut repo = Repo::open(root)?;
        commit::commit_selected(
            &mut repo,
            &message,
            &author,
            paths.as_deref(),
            layers.as_deref(),
        )
    })
    .await
}

/// Commits reachable from the current branch tip, in stored (topological) order — commits
/// on merged branches appear, commits unique to other branches don't.
#[tauri::command]
pub async fn list_commits(
    path: String,
    all_branches: Option<bool>,
) -> std::result::Result<Vec<Commit>, String> {
    run(move || {
        let root = Path::new(&path);
        read_consistent(root, || {
            let repo = Repo::open_light(root)?;
            // Default scope is the current branch only — every existing caller (legacy history
            // graph, inspector, performance) depends on that. The Version Map opts in.
            let reach = if all_branches.unwrap_or(false) {
                repo.branches
                    .branches
                    .values()
                    .filter(|t| !t.is_empty())
                    .flat_map(|t| commit::ancestors(&repo.commits, t))
                    .collect()
            } else {
                match repo.branches.tip() {
                    Some(tip) => commit::ancestors(&repo.commits, tip),
                    None => return Ok(Vec::new()),
                }
            };
            Ok(repo
                .commits
                .iter()
                .filter(|c| reach.contains(&c.id))
                .cloned()
                .collect())
        })
    })
    .await
}

// --- branches ---------------------------------------------------------------------------

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BranchDto {
    pub name: String,
    pub tip: Option<String>,
    pub current: bool,
}

fn branch_dtos(repo: &Repo) -> Vec<BranchDto> {
    repo.branches
        .branches
        .iter()
        .map(|(name, tip)| BranchDto {
            name: name.clone(),
            tip: (!tip.is_empty()).then(|| tip.clone()),
            current: *name == repo.branches.current,
        })
        .collect()
}

#[tauri::command]
pub async fn list_branches(path: String) -> std::result::Result<Vec<BranchDto>, String> {
    run(move || {
        let root = Path::new(&path);
        read_consistent(root, || {
            let repo = Repo::open_without_log(root)?;
            Ok(branch_dtos(&repo))
        })
    })
    .await
}

/// Create a branch and switch to it. Without `base`/`commit` it starts at the current tip
/// (instant — the tree is identical); with a different `base` branch, or with an arbitrary
/// `commit` id, it materializes that tree, which needs the full repo (chains) and a clean
/// working tree. `commit` wins if both are somehow passed.
#[tauri::command]
pub async fn create_branch(
    path: String,
    name: String,
    base: Option<String>,
    commit: Option<String>,
) -> std::result::Result<Vec<BranchDto>, String> {
    run_heavy(move || {
        let root = Path::new(&path);
        let _lock = RepoLock::acquire(root, "creating a branch")?;
        let mut repo = if base.is_some() || commit.is_some() {
            Repo::open(root)?
        } else {
            Repo::open_light(root)?
        };
        match commit.as_deref() {
            Some(id) => crate::branch::create_branch_at(&mut repo, &name, id)?,
            None => crate::branch::create_branch(&mut repo, &name, base.as_deref())?,
        }
        Ok(branch_dtos(&repo))
    })
    .await
}

/// Switch the working tree to `name`; rewrites only files that differ between the branches.
#[tauri::command]
pub async fn switch_branch(
    path: String,
    name: String,
) -> std::result::Result<Vec<BranchDto>, String> {
    run_heavy(move || {
        let root = Path::new(&path);
        let _lock = RepoLock::acquire(root, "switching branches")?;
        let mut repo = Repo::open(root)?;
        crate::branch::switch_branch(&mut repo, &name)?;
        Ok(branch_dtos(&repo))
    })
    .await
}

/// Merge `source` into the current branch (fast-forward or two-parent merge commit).
#[tauri::command]
pub async fn merge_branch(
    path: String,
    source: String,
    author: String,
) -> std::result::Result<Commit, String> {
    run_heavy(move || {
        let root = Path::new(&path);
        let _lock = RepoLock::acquire(root, "merging branches")?;
        let mut repo = Repo::open(root)?;
        crate::branch::merge_branch(&mut repo, &source, &author)
    })
    .await
}

#[tauri::command]
pub async fn delete_branch(
    path: String,
    name: String,
) -> std::result::Result<Vec<BranchDto>, String> {
    run_heavy(move || {
        let root = Path::new(&path);
        let _lock = RepoLock::acquire(root, "deleting a branch")?;
        let mut repo = Repo::open_light(root)?;
        crate::branch::delete_branch(&mut repo, &name)?;
        Ok(branch_dtos(&repo))
    })
    .await
}

/// Report layer metadata changes (opacity/blend/name, added/removed) for a .kra
/// between two commits, by diffing each version's maindoc.xml.
#[tauri::command]
pub async fn layer_diff(
    path: String,
    file: String,
    old_commit: String,
    new_commit: String,
) -> std::result::Result<Vec<LayerDiff>, String> {
    run_heavy(move || {
        let repo = Repo::open(Path::new(&path))?;
        // Pull just maindoc.xml out of each side's manifest — rebuilding the whole archive
        // (every tile of every layer) for one small entry dominated this command's cost.
        let maindoc = |commit_id: &str| -> Result<Vec<u8>> {
            let tree = commit::tree_at_commit(&repo.commits, commit_id)
                .ok_or_else(|| KvcError::NoCommit(commit_id.to_string()))?;
            let f = tree
                .get(&file)
                .ok_or_else(|| KvcError::NotTracked(file.clone()))?;
            let hash = f
                .content
                .as_deref()
                .ok_or_else(|| KvcError::NotTracked(format!("{file} (deleted)")))?;
            let manifest = kra::load_manifest(&repo, &file, hash)?;
            kra::entry_bytes(&repo, &file, &manifest, "maindoc.xml")?
                .ok_or_else(|| KvcError::CorruptZip("no maindoc.xml".into()))
        };
        kra::diff_maindoc(&maindoc(&old_commit)?, &maindoc(&new_commit)?)
    })
    .await
}

/// Restore the whole working tree to `commit_id` and record it as a new commit.
#[tauri::command]
pub async fn rollback_to_commit(
    path: String,
    commit_id: String,
    author: String,
) -> std::result::Result<Commit, String> {
    run_heavy(move || {
        let root = Path::new(&path);
        let _lock = RepoLock::acquire(root, "rolling back")?;
        let mut repo = Repo::open(root)?;
        match commit::rollback_to_commit(&mut repo, &commit_id, &author) {
            Err(crate::error::KvcError::Nothing) => Err(crate::error::KvcError::BadIndex(
                "already at this version".into(),
            )),
            other => other,
        }
    })
    .await
}

/// Undo the last commit, keeping working-tree changes. Returns the new head (or null).
#[tauri::command]
pub async fn undo_last_commit(path: String) -> std::result::Result<Option<Commit>, String> {
    run_heavy(move || {
        let root = Path::new(&path);
        let _lock = RepoLock::acquire(root, "undoing the last commit")?;
        let mut repo = Repo::open(root)?;
        commit::undo_last_commit(&mut repo)
    })
    .await
}

/// Discard uncommitted working-tree changes, restoring them to the current branch tip's
/// committed content — no new commit. `paths` empty discards every dirty file; otherwise only
/// those relative paths are touched (the frontend passes just the unstaged ones, since staging
/// is a UI-only concept the backend doesn't track).
#[tauri::command]
pub async fn discard_changes(path: String, paths: Vec<String>) -> std::result::Result<(), String> {
    run_heavy(move || {
        let root = Path::new(&path);
        let _lock = RepoLock::acquire(root, "discarding changes")?;
        let mut repo = Repo::open(root)?;
        let tip = repo
            .branches
            .tip()
            .ok_or_else(|| crate::error::KvcError::NoCommit(String::new()))?
            .to_string();
        let filter = if paths.is_empty() {
            None
        } else {
            Some(paths.as_slice())
        };
        commit::discard_working_changes(&mut repo, &tip, filter)
    })
    .await
}

// --- stashes ----------------------------------------------------------------------------

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StashDto {
    pub id: String,
    pub label: String,
    pub author: String,
    pub timestamp: String,
    pub branch: String,
    pub changes: Vec<FileChange>,
}

/// Stashes newest-first for the UI (the engine stores them oldest-first). The order is load-
/// bearing: "bring back the latest" takes the first row. Stream hashes stay backend-side — the
/// frontend only ever shows which files a stash holds.
pub fn stash_dtos(repo: &Repo) -> Vec<StashDto> {
    crate::stash::list(repo)
        .iter()
        .rev()
        .map(|s| StashDto {
            id: s.id.clone(),
            label: s.label.clone(),
            author: s.author.clone(),
            timestamp: s.timestamp.clone(),
            branch: s.branch.clone(),
            changes: s
                .files
                .iter()
                .map(|f| FileChange {
                    path: f.path.clone(),
                    status: f.status.clone(),
                })
                .collect(),
        })
        .collect()
}

#[tauri::command]
pub async fn list_stashes(path: String) -> std::result::Result<Vec<StashDto>, String> {
    run(move || {
        let repo = Repo::open_without_log(Path::new(&path))?;
        Ok(stash_dtos(&repo))
    })
    .await
}

/// Set the working tree's changes aside and revert the files on disk. `paths` empty sets aside
/// everything dirty; otherwise only those relative paths (the frontend passes its staged or
/// untracked selection, since staging is a UI-only concept the backend doesn't track).
#[tauri::command]
pub async fn create_stash(
    path: String,
    label: String,
    author: String,
    paths: Option<Vec<String>>,
) -> std::result::Result<Vec<StashDto>, String> {
    run_heavy(move || {
        let root = Path::new(&path);
        let _lock = RepoLock::acquire(root, "setting work aside")?;
        // Full open: storing the stashed content writes streams, which a light repo forbids.
        let mut repo = Repo::open(root)?;
        crate::stash::create(&mut repo, &label, &author, paths.as_deref())?;
        Ok(stash_dtos(&repo))
    })
    .await
}

/// Bring a stash back into the working tree and take it off the shelf. A conflicting `.kra` (one
/// edited since it was set aside) is *merged* — its set-aside layers fold into the working file —
/// so this returns normally there; see [`crate::stash::pop`]. Errors `KvcError::StashConflict`
/// (message prefix `"stash conflict"`, matched by the frontend for a save-or-discard prompt) only
/// for a conflict that can't be merged — a non-`.kra` file or a stashed deletion onto edited work.
#[tauri::command]
pub async fn pop_stash(path: String, id: String) -> std::result::Result<Vec<StashDto>, String> {
    run_heavy(move || {
        let root = Path::new(&path);
        let _lock = RepoLock::acquire(root, "bringing back set-aside work")?;
        let mut repo = Repo::open(root)?;
        crate::stash::pop(&mut repo, &id)?;
        Ok(stash_dtos(&repo))
    })
    .await
}

#[tauri::command]
pub async fn drop_stash(path: String, id: String) -> std::result::Result<Vec<StashDto>, String> {
    run(move || {
        let root = Path::new(&path);
        let _lock = RepoLock::acquire(root, "removing set-aside work")?;
        let mut repo = Repo::open_light(root)?;
        crate::stash::drop_one(&mut repo, &id)?;
        Ok(stash_dtos(&repo))
    })
    .await
}

#[tauri::command]
pub async fn drop_all_stashes(path: String) -> std::result::Result<usize, String> {
    run(move || {
        let root = Path::new(&path);
        let _lock = RepoLock::acquire(root, "clearing the shelf")?;
        let mut repo = Repo::open_light(root)?;
        crate::stash::drop_all(&mut repo)
    })
    .await
}

/// Reconstruct `file` as of `commit_id` and write it back into the working tree.
#[tauri::command]
pub async fn restore_file(
    path: String,
    file: String,
    commit_id: String,
) -> std::result::Result<(), String> {
    run_heavy(move || {
        let root = Path::new(&path);
        let _lock = RepoLock::acquire(root, "restoring a file")?;
        let mut repo = Repo::open(root)?;
        repo.ensure_writable()?;
        // Verified rebuild: these bytes replace a file in the working tree. Rebuilt straight into
        // the temp file beside it, like every other restore, never held whole in memory.
        repo.verify_reads = true;
        let content = commit::content_at_commit(&repo, &file, &commit_id)?;
        let target: PathBuf = crate::repo::safe_join(&repo.root, &file)?;
        crate::repo::write_file_atomic_with(&target, |out| {
            kra::write_kra(&repo, &file, content, out)?;
            Ok(())
        })?;
        Ok(())
    })
    .await
}

// --- per-commit visual diff ------------------------------------------------------------
// DTOs mirror the frontend `DiffEntry` union in src/types.ts (serde camelCase). Art (.kra)
// files carry real per-layer PNG rasters + a composite; other files get a minimal text entry.

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct RegionDto {
    x: f64,
    y: f64,
    w: f64,
    h: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    label: Option<String>,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct BoundsDto {
    pub x: i64,
    pub y: i64,
    pub w: i64,
    pub h: i64,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct LayerDto {
    pub id: String,
    /// The id of the **top-level** layer this one sits under — its own `id` when it already is
    /// one. Krita's stack is a tree but this list is flat, so without it the Changes panel can
    /// only guess which row a nested change belongs to. That guess was fine while the rows were
    /// read-only; it is not fine now that a row is a checkbox deciding what gets saved, since
    /// layer-subset staging acts on top-level layers only (`stage::stage_kra`).
    pub top_level_id: String,
    /// The id of the group this layer sits directly inside; omitted for a top-level layer. Unlike
    /// `top_level_id` this is the real tree, so nested groups resolve to their own parent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
    pub name: String,
    pub opacity: i64,
    pub blend_mode: String,
    /// Krita's own `compositeop` (e.g. "darken", "svg:multiply"). `blend_mode` folds every op the
    /// canvas can't draw into "normal", which is fine for rendering but would turn "Darken to
    /// Lighten" into "normal to normal" in a property diff, so the UI labels from this one.
    pub blend_op: String,
    pub change: String,
    /// What changed on a `modified` layer, most important first: any of "pixels", "visibility",
    /// "moved", "opacity", "blend", "renamed". Several can apply at once. Empty for every other
    /// `change`, since added and removed already say everything.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub changes: Vec<String>,
    /// The layer's properties in the parent version, present when any of them changed (anything
    /// in `changes` besides "pixels"). The top-level fields always describe the new side, so
    /// without this the diff could show what a property became but never what it was.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prev: Option<PrevLayerDto>,
    /// `<layer visible>` — false for a Krita-hidden layer.
    pub visible: bool,
    /// Krita nodetype (e.g. "paintlayer", "grouplayer"); the UI maps it to a friendly label.
    pub layer_type: String,
    /// The layer's painted-area bounding box in image pixels (tile-granular), if it has tiles.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bounds: Option<BoundsDto>,
    /// Inner SVG `<image>` markup for each state, or null when the layer is absent then.
    pub before: Option<String>,
    pub after: Option<String>,
    /// The same markup pointing at a small thumbnail, for the layer list — omitted where there is
    /// none, and the list falls back to `before`/`after`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub before_thumb: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub after_thumb: Option<String>,
    /// This layer's own changed-pixel highlight, diffed from its before/after rasters — the
    /// composite's overlay must not be reused per layer. Only populated for `change == "modified"`
    /// layers (added/removed have no before/after pair); empty otherwise. Mirrors the composite
    /// fields on `ArtDiffDto` but scoped to this layer.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diff_image: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diff_outline: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub regions: Vec<RegionDto>,
}

/// A modified layer's properties as they were in the parent version. See `LayerDto::prev`.
#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct PrevLayerDto {
    pub name: String,
    pub opacity: i64,
    pub blend_mode: String,
    pub blend_op: String,
    pub visible: bool,
    /// The group it sat directly inside then; omitted when it was top-level.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
    /// That group's name, carried here because the group may no longer exist in the new version,
    /// so the UI can't look it up in the layer list.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_name: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ArtDiffDto {
    pub path: String,
    pub status: String,
    pub width: u32,
    pub height: u32,
    /// Canvas resolution (DPI); omitted when unknown (0).
    #[serde(skip_serializing_if = "is_zero")]
    pub dpi: f64,
    /// Color space name (e.g. "RGBA") and ICC profile from maindoc.xml; empty when absent.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub color_model: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub color_profile: String,
    pub layers: Vec<LayerDto>,
    pub regions: Vec<RegionDto>,
    /// Composite (mergedimage.png) for each state as `<image>` markup — the reliable composite.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub before_image: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub after_image: Option<String>,
    /// Changed-pixel mask as `<image>` markup: transparent except where the composites differ.
    /// Drives the "pixels" highlight; computed off the composite so it ships with the first diff.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diff_image: Option<String>,
    /// SVG path data (normalized 0..1) outlining the changed pixels' silhouette — the frontend
    /// scales it to the viewBox and strokes it dashed. Hugs the change, not a bounding box.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diff_outline: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TextDiffDto {
    path: String,
    status: String,
    lines: Vec<serde_json::Value>,
}

/// One swatch in a palette diff — `#RRGGBB` on each side, `None` where the swatch is absent.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SwatchDto {
    name: String,
    before: Option<String>,
    after: Option<String>,
    change: String,
}

/// Structured color-palette diff (.gpl/.kpl/.aco/.ase) — mirrors `PaletteDiff` in `src/types.ts`.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PaletteDiffDto {
    path: String,
    status: String,
    columns: u32,
    swatches: Vec<SwatchDto>,
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum DiffEntryDto {
    Art(ArtDiffDto),
    Text(TextDiffDto),
    Palette(PaletteDiffDto),
}

/// Assemble a palette DTO from both sides, each already parsed with its own format (an embedded
/// palette can be `.gpl` on one side and `.kpl` on the other). `None` when neither side parsed.
fn palette_dto_from(
    path: &str,
    status: &str,
    old: Option<&crate::palette::Palette>,
    new: Option<&crate::palette::Palette>,
) -> Option<PaletteDiffDto> {
    if old.is_none() && new.is_none() {
        return None;
    }
    let d = crate::palette::diff(old, new);
    Some(PaletteDiffDto {
        path: path.to_string(),
        status: status.to_string(),
        columns: d.columns,
        swatches: d
            .swatches
            .into_iter()
            .map(|s| SwatchDto {
                name: s.name,
                before: s.before,
                after: s.after,
                change: s.change.to_string(),
            })
            .collect(),
    })
}

/// The logical identity of an embedded palette entry — its basename with the palette extension
/// and any trailing Krita version segment (`.NNNN`) stripped. Collapses the several files Krita
/// keeps for one palette (e.g. `sun-set.gpl` + `sun-set.0006.kpl`) onto one key.
fn palette_logical_key(entry: &str) -> String {
    let base = entry.rsplit('/').next().unwrap_or(entry).to_lowercase();
    let stem = [".kpl", ".gpl", ".aco", ".ase"]
        .iter()
        .find_map(|e| base.strip_suffix(e))
        .unwrap_or(&base);
    match stem.rsplit_once('.') {
        Some((head, ver)) if !ver.is_empty() && ver.bytes().all(|b| b.is_ascii_digit()) => {
            head.to_string()
        }
        _ => stem.to_string(),
    }
}

/// One representative entry per logical palette in `src`, preferring Krita's native `.kpl` and
/// then the highest version — so format duplicates and stale exports collapse to a single diff.
fn logical_palette_reps(src: &kra::KraSource) -> std::collections::HashMap<String, String> {
    let rank = |n: &str| (n.to_lowercase().ends_with(".kpl"), n.to_string());
    let mut map: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    for name in src.palette_entry_names() {
        let key = palette_logical_key(&name);
        match map.get(&key) {
            Some(cur) if rank(cur) >= rank(&name) => {}
            _ => {
                map.insert(key, name);
            }
        }
    }
    map
}

/// Diffs the document palettes embedded inside a `.kra` against the parent version. Krita keeps
/// several files per palette (native `.kpl` plus `.gpl` exports, versioned `.NNNN` copies), so
/// entries are collapsed to one representative per logical palette; unchanged palettes are
/// dropped, and each result is keyed `<kra>::<palette-file>` so the frontend can label/route it.
fn kra_palette_dtos(
    repo: &Repo,
    relpath: &str,
    new_src: &kra::KraSource,
    old_src: Option<&kra::KraSource>,
) -> Vec<PaletteDiffDto> {
    let new_reps = logical_palette_reps(new_src);
    let old_reps = old_src.map(logical_palette_reps).unwrap_or_default();

    let mut keys: Vec<&String> = new_reps.keys().collect();
    keys.extend(old_reps.keys().filter(|k| !new_reps.contains_key(*k)));

    keys.into_iter()
        .filter_map(|key| {
            let new_name = new_reps.get(key);
            let old_name = old_reps.get(key);
            let new_hash = new_name.and_then(|n| new_src.entry_hash(n));
            let old_hash = old_name.and_then(|n| old_src.and_then(|o| o.entry_hash(n)));
            if new_hash.is_some() && new_hash == old_hash {
                return None; // unchanged embedded palette
            }
            // Parse each side with its own entry name so the format dispatch is correct even when
            // the representative flips format across versions.
            let new = new_name.and_then(|n| {
                new_src
                    .entry_bytes(repo, relpath, n)
                    .ok()
                    .flatten()
                    .and_then(|b| crate::palette::parse(n, &b))
            });
            let old = old_name.and_then(|n| {
                old_src.and_then(|o| {
                    o.entry_bytes(repo, relpath, n)
                        .ok()
                        .flatten()
                        .and_then(|b| crate::palette::parse(n, &b))
                })
            });
            let status = match (old.is_some(), new.is_some()) {
                (false, _) => "A",
                (true, false) => "D",
                (true, true) => "M",
            };
            let basename = new_name
                .or(old_name)
                .map(|n| n.rsplit('/').next().unwrap_or(n))
                .unwrap_or(key);
            let dto_path = format!("{relpath}::{basename}");
            let dto = palette_dto_from(&dto_path, status, old.as_ref(), new.as_ref())?;
            // A byte change with no swatch-level change (Krita re-serializing IDs/order on save)
            // isn't worth a panel — only surface palettes whose swatches actually changed.
            dto.swatches
                .iter()
                .any(|s| s.change != "unchanged")
                .then_some(dto)
        })
        .collect()
}

/// Krita opacity (0..255) → the UI's 0..100 scale.
fn to_percent(op: i64) -> i64 {
    ((op as f64) * 100.0 / 255.0).round() as i64
}

/// serde skip predicate for an omit-when-zero DPI.
fn is_zero(v: &f64) -> bool {
    *v == 0.0
}

/// Krita compositeop → the UI's BlendMode union (unknown ops fall back to "normal").
fn blend_mode(op: &str) -> String {
    match op {
        "multiply" | "svg:multiply" => "multiply",
        "screen" | "svg:screen" => "screen",
        "overlay" | "svg:overlay" => "overlay",
        "add" | "linear_dodge" => "add",
        _ => "normal",
    }
    .to_string()
}

fn layer_id(l: &LayerNode) -> String {
    if l.uuid.is_empty() {
        l.name.clone()
    } else {
        l.uuid.clone()
    }
}

/// The id of `l`'s top-level ancestor — `l`'s own when it already is one. `LayerNode::top` is an
/// index rather than an id precisely so the "uuid, or name when there's no uuid" rule stays in
/// [`layer_id`] alone; this is the one place that resolves it.
fn top_level_id(meta: &kra::ImageMeta, l: &LayerNode) -> String {
    l.top
        .and_then(|t| meta.layers.get(t))
        .map_or_else(|| layer_id(l), layer_id)
}

/// The id of the group `l` sits directly inside, or `None` when it is top-level.
fn parent_id(meta: &kra::ImageMeta, l: &LayerNode) -> Option<String> {
    l.parent.and_then(|p| meta.layers.get(p)).map(layer_id)
}

/// Ids of the layers that **moved** in the stack between `old` and `new`: into a different group,
/// or to a different place among their siblings.
///
/// Comparing each layer's position is not enough, because dragging one layer up shifts every
/// layer it passed, and adding or deleting a layer shifts everything above it. So within each
/// group, the layers present on both sides are lined up in new order by their old position, and
/// the longest run already in order counts as having stayed. Everything outside that run moved.
/// Dragging one layer then flags that layer alone. A plain swap of two flags one of them, since
/// either reading is equally true.
fn moved_layers(old: &kra::ImageMeta, new: &kra::ImageMeta) -> HashSet<String> {
    let old_pos: HashMap<String, (usize, Option<String>)> = old
        .layers
        .iter()
        .enumerate()
        .map(|(i, l)| (layer_id(l), (i, parent_id(old, l))))
        .collect();
    let mut moved = HashSet::new();
    // Per group (None = top level): old positions of the siblings that stayed in it, new order.
    let mut groups: HashMap<Option<String>, Vec<(String, usize)>> = HashMap::new();
    for l in &new.layers {
        let id = layer_id(l);
        let Some((at, old_parent)) = old_pos.get(&id) else {
            continue; // added
        };
        let parent = parent_id(new, l);
        if *old_parent != parent {
            moved.insert(id);
        } else {
            groups.entry(parent).or_default().push((id, *at));
        }
    }
    for siblings in groups.values() {
        // Longest increasing run of old positions. A Krita group holds tens of layers, so the
        // quadratic version is plenty and much easier to check than the n log n one.
        let n = siblings.len();
        let mut len = vec![1usize; n];
        let mut prev = vec![usize::MAX; n];
        for i in 0..n {
            for j in 0..i {
                if siblings[j].1 < siblings[i].1 && len[j] + 1 > len[i] {
                    len[i] = len[j] + 1;
                    prev[i] = j;
                }
            }
        }
        let mut kept = vec![false; n];
        let mut at = (0..n).max_by_key(|&i| len[i]);
        while let Some(i) = at {
            kept[i] = true;
            at = (prev[i] != usize::MAX).then_some(prev[i]);
        }
        for (i, (id, _)) in siblings.iter().enumerate() {
            if !kept[i] {
                moved.insert(id.clone());
            }
        }
    }
    moved
}

/// Composite (mergedimage.png) as a capped PNG data URL. The decode/resize/encode runs once per
/// unique composite — the result is disk-cached in `.kvc/cache/` keyed by the entry's content
/// hash, and on a hit `bytes` is never called (no reconstruct at all) and the cached file isn't
/// read either: the URL is all anyone here needs.
fn composite_data_url(
    repo: &Repo,
    content_hash: Option<String>,
    bytes: impl FnOnce() -> Result<Option<Vec<u8>>>,
) -> Result<Option<String>> {
    let cache_dir = repo.cache_dir();
    let key = content_hash.map(|h| kra::composite_cache_key(&h));
    if let Some(url) = key
        .as_deref()
        .and_then(|k| crate::raster::cached_url(&repo.store, &cache_dir, k))
    {
        return Ok(Some(url));
    }
    let Some(b) = bytes()? else { return Ok(None) };
    let capped = crate::raster::cap_png(&b);
    if let Some(k) = &key {
        crate::raster::cache_write(&cache_dir, k, &capped);
        return Ok(Some(crate::raster::raster_url(
            &repo.store,
            &cache_dir,
            k,
            &capped,
        )));
    }
    Ok(Some(crate::raster::png_bytes_to_data_url(&capped)))
}

/// The composite for a `.kra` version that carries no `mergedimage.png` of its own — stack its
/// layers ourselves.
///
/// A **layer-subset version** (`stage::stage_kra`) drops Krita's composite deliberately, rather
/// than ship a render showing layers the version doesn't contain. Without this, such a version
/// would have a blank thumbnail on the Version Map, since `VersionNode` draws `afterImage` and
/// `commit_diff` fetches no per-layer rasters.
///
/// Cached like every other raster and keyed by the version's content, so the rasterization below
/// happens once per version. On a cold cache it costs one raster per paint layer — but those are
/// the same content-addressed layer rasters `commit_layers` writes, so the diff viewer warms this
/// and vice versa. Only committed versions get a key (a working file has no manifest); a working
/// `.kra` without a composite falls through to the frontend's SVG layer stacker.
///
/// ponytail: holds every layer's capped PNG at once (~2 MB each) before compositing. Bounded by
/// `run_heavy`'s two permits, and no worse than `commit_layers` streaming the same set. Composite
/// incrementally if a pathological layer count ever shows up.
fn stacked_composite_url(
    repo: &Repo,
    path: &str,
    src: &kra::KraSource,
    meta: &kra::ImageMeta,
    tile_cache: &crate::delta::TileCache,
) -> Result<Option<String>> {
    let kra::KraSource::Committed(manifest) = src else {
        return Ok(None);
    };
    let key = kra::stack_cache_key(&manifest.version_key());
    let cache_dir = repo.cache_dir();
    if let Some(url) = crate::raster::cached_url(&repo.store, &cache_dir, &key) {
        return Ok(Some(url));
    }

    let (w, h) = (meta.width, meta.height);
    // Bottom→top: `parse_image_meta` preserves Krita's document order, which is top-first.
    // Choosing the contributing layers is cheap and needs `meta` by index, so it stays serial;
    // fetching their rasters is not — each one replays that layer's tiles — and doing them one at
    // a time was the only serial stretch on a path that is `par_iter` everywhere else. This runs
    // for every layer-subset version, which by design carries no `mergedimage.png` of its own.
    let plan: Vec<(&str, f32, String)> = meta
        .layers
        .iter()
        .enumerate()
        .rev()
        .filter(|(_, l)| !l.filename.is_empty()) // a group has no pixels of its own
        .filter_map(|(i, l)| {
            // ponytail: folds in only the *top-level* ancestor's opacity and visibility, which is
            // what `LayerNode::top` records. A group nested inside another group contributes its
            // own opacity only when it is that top-level one. This renders a preview, so the gap
            // is cosmetic; recording the full parent chain is the upgrade.
            let group = match l.top {
                Some(t) if t != i => meta.layers.get(t),
                _ => None,
            };
            if !l.visible || group.is_some_and(|g| !g.visible) {
                return None;
            }
            let opacity =
                (l.opacity as f32 / 255.0) * group.map_or(1.0, |g| g.opacity as f32 / 255.0);
            (opacity > 0.0).then(|| (l.filename.as_str(), opacity, blend_mode(&l.blend)))
        })
        .collect();

    // rayon's `map` + `collect` preserves order, so the stack stays bottom→top.
    let rasters: Vec<(kra::LayerRaster, f32, String)> = plan
        .into_par_iter()
        .map(|(filename, opacity, blend)| {
            let r = src.layer_raster(repo, path, &meta.name, filename, w, h, tile_cache)?;
            Ok(r.map(|r| (r, opacity, blend)))
        })
        .collect::<Result<Vec<_>>>()?
        .into_iter()
        .flatten()
        .collect();

    let pngs: Vec<_> = rasters
        .iter()
        .filter_map(|(r, o, b)| Some((r.png(&cache_dir)?, *o, b)))
        .collect();
    let stack: Vec<crate::raster::StackLayer> = pngs
        .iter()
        .map(|(png, o, b)| crate::raster::StackLayer {
            png,
            opacity: *o,
            blend: b,
        })
        .collect();
    let Some(png) = crate::raster::composite_stack(&stack) else {
        return Ok(None);
    };
    crate::raster::cache_write(&cache_dir, &key, &png);
    Ok(Some(crate::raster::raster_url(
        &repo.store,
        &cache_dir,
        &key,
        &png,
    )))
}

/// A cached change mask's URL, outline and box: from the text chunks the mask carries
/// ([`crate::raster::mask_meta`]), never decoding its pixels — or, for a mask cached before those
/// existed, by decoding it and tracing again. `None` on a cache miss.
#[allow(clippy::type_complexity)]
fn cached_overlay(
    repo: &Repo,
    key: &str,
) -> Option<(String, Option<String>, Option<(f64, f64, f64, f64)>)> {
    let cache_dir = repo.cache_dir();
    let url = crate::raster::cached_url(&repo.store, &cache_dir, key)?;
    let (outline, bbox) =
        match crate::raster::mask_meta(&crate::raster::cache_path(&cache_dir, key)) {
            Some(meta) => meta,
            None => {
                let png = crate::raster::cache_read(&cache_dir, key)?;
                (
                    crate::raster::outline_from_mask_png(&png),
                    crate::raster::bbox_from_mask_png(&png),
                )
            }
        };
    Some((url, outline, bbox))
}

/// The changed-pixel highlight for a diff: the accent mask as a capped PNG URL, plus the SVG path
/// (normalized 0..1) that outlines the changed pixels' silhouette. Keyed by both composite content
/// hashes, so a warm cache reads neither composite; on a miss both raw `mergedimage.png` bytes are
/// pulled (each behind its own deferred closure, mirroring `composite_data_url`) and diffed.
/// `(None, None)` when either side is missing (added/removed file) or can't be decoded.
fn diff_overlay_parts(
    repo: &Repo,
    before_hash: Option<&str>,
    after_hash: Option<&str>,
    before_bytes: impl FnOnce() -> Result<Option<Vec<u8>>>,
    after_bytes: impl FnOnce() -> Result<Option<Vec<u8>>>,
) -> Result<(Option<String>, Option<String>)> {
    let (Some(bh), Some(ah)) = (before_hash, after_hash) else {
        return Ok((None, None));
    };
    let cache_dir = repo.cache_dir();
    let key = kra::diff_cache_key(bh, ah);
    if let Some((url, outline, _)) = cached_overlay(repo, &key) {
        return Ok((Some(url), outline));
    }
    let (Some(before), Some(after)) = (before_bytes()?, after_bytes()?) else {
        return Ok((None, None));
    };
    let Some((mask, outline, _)) = crate::raster::diff_overlay_full(&before, &after) else {
        return Ok((None, None));
    };
    crate::raster::cache_write(&cache_dir, &key, &mask);
    let url = crate::raster::raster_url(&repo.store, &cache_dir, &key, &mask);
    Ok((Some(url), outline))
}

/// A single layer's changed-pixel highlight: diff its before/after capped rasters into a mask PNG
/// URL, an outline path, and a region box. Mirrors [`diff_overlay_parts`] but scoped to one layer
/// and keyed by both layer raster cache keys (so it's content-addressed and shared across
/// working/committed views of identical pixels). The pixels are already in hand from building the
/// layer URLs, so no re-decode of source tiles. The region box is **normalized 0..1** — the same
/// convention as the composite's `changed_region` (the frontend's `boxOverlay` scales it to the
/// viewBox), so it must NOT be pre-scaled to pixels or it overflows the canvas. Meant only for
/// modified layers where both sides exist.
fn layer_diff_overlay(
    repo: &Repo,
    before: &kra::LayerRaster,
    after: &kra::LayerRaster,
) -> (Option<String>, Option<String>, Vec<RegionDto>) {
    let region = |bbox: Option<(f64, f64, f64, f64)>| -> Vec<RegionDto> {
        match bbox {
            Some((x, y, w, h)) => vec![RegionDto {
                x,
                y,
                w,
                h,
                label: None,
            }],
            None => Vec::new(),
        }
    };
    let cache_dir = repo.cache_dir();
    let key = kra::layer_diff_cache_key(&before.key, &after.key);
    if let Some((url, outline, bbox)) = cached_overlay(repo, &key) {
        return (Some(url), outline, region(bbox));
    }
    let (Some(before_png), Some(after_png)) = (before.png(&cache_dir), after.png(&cache_dir))
    else {
        return (None, None, Vec::new());
    };
    let Some((mask, outline, bbox)) = crate::raster::diff_overlay_full_with(
        &before_png,
        &after_png,
        crate::raster::LAYER_DIFF_THRESHOLD,
    ) else {
        return (None, None, Vec::new());
    };
    crate::raster::cache_write(&cache_dir, &key, &mask);
    let url = crate::raster::raster_url(&repo.store, &cache_dir, &key, &mask);
    (Some(url), outline, region(bbox))
}

/// Build the visual diff for one `.kra` file: layer metadata + composite, and (only when
/// `with_rasters`) each layer's before/after PNG. The composite (mergedimage.png) and metadata
/// are cheap; the per-layer rasters are the expensive part, so the default per-commit diff omits
/// them (`with_rasters = false`) and the UI fetches them lazily via `commit_layers`/`working_layers`.
/// `on_layer` (raster path only) is called with each finished layer as rayon completes it —
/// out of order — so the UI can render layers progressively instead of waiting for the slowest.
///
/// `old_manifest` is the parent version's, loaded by the caller once: every layer/region/composite
/// read below reuses it, and so does the caller's embedded-palette diff — it used to be loaded
/// twice per diff. The new side is either a committed manifest or an in-memory working file.
pub fn art_diff_dto(
    repo: &Repo,
    path: &str,
    status: &str,
    new_src: &kra::KraSource,
    old_manifest: Option<&kra::KraManifest>,
    with_rasters: bool,
    on_layer: Option<&(dyn Fn(LayerDto) + Sync)>,
) -> Result<ArtDiffDto> {
    let new_meta = {
        let xml = new_src
            .entry_bytes(repo, path, "maindoc.xml")?
            .ok_or_else(|| KvcError::CorruptZip("no maindoc.xml".into()))?;
        kra::parse_image_meta(&xml)?
    };
    let (w, h) = (new_meta.width, new_meta.height);

    let old_meta = match &old_manifest {
        Some(m) => match kra::entry_bytes(repo, path, m, "maindoc.xml")? {
            Some(xml) => Some(kra::parse_image_meta(&xml)?),
            None => None,
        },
        None => None,
    };
    // Borrow the new side's tile grid once — feeds both the change detection below and each
    // layer's painted-area bounds (kra::layer_bounds) in the loop.
    let new_index = new_src.tile_index_ref();
    // Krita renumbers `layerN` data files whenever the stack changes (adding one layer shifts
    // every layer above it), so an untouched layer's archive path differs between two versions.
    // Pair each new-side layer entry with the path the *same* layer — matched by id, the way the
    // loop below already matches metadata and rasters — had on the old side, so change detection
    // compares tiles rather than filenames. "" for a layer with no counterpart: no entry path is
    // empty, so its tiles all count as new (it's an added layer, and its area really did change).
    let pair_paths: Vec<(String, String)> = match &old_meta {
        Some(om) => new_meta
            .layers
            .iter()
            .filter(|nl| !nl.filename.is_empty())
            .map(|nl| {
                let old_path = om
                    .layers
                    .iter()
                    .find(|o| layer_id(o) == layer_id(nl))
                    .filter(|o| !o.filename.is_empty())
                    .map(|o| format!("{}/layers/{}", om.name, o.filename))
                    .unwrap_or_default();
                (
                    format!("{}/layers/{}", new_meta.name, nl.filename),
                    old_path,
                )
            })
            .collect(),
        None => Vec::new(),
    };
    let entry_pairs: std::collections::HashMap<&str, &str> = pair_paths
        .iter()
        .map(|(n, o)| (n.as_str(), o.as_str()))
        .collect();
    // One tile cache for the whole request: before/after sides of a modified layer share most
    // tiles by content hash, so each shared tile reconstructs once — and the pixel comparison
    // below warms it for the layer rasters that follow.
    let tile_cache = crate::delta::TileCache::new();

    // Which layers changed *visibly*, and where, at full resolution. Tile hashes only pre-filter:
    // a layer counts as modified when a pixel inside the canvas differs, so a tap past the canvas
    // edge, a transparent tile appearing, or the same pixels stored differently no longer read as
    // an edit with nothing to show.
    let pixel_diff = match &old_manifest {
        Some(m) => kra::diff_tile_pixels(
            repo,
            path,
            &kra::KraSource::Committed(m),
            new_src,
            &entry_pairs,
            w,
            h,
            &tile_cache,
        ),
        None => kra::PixelDiff::default(),
    };
    let changed_entries = &pixel_diff.changed_paths;

    // "meet" (not "none"): rasters keep their own aspect ratio, letterboxed inside the document
    // box — a before-side from a version with different canvas dimensions must not stretch.
    let img = |url: String| {
        format!("<image href=\"{url}\" x=\"0\" y=\"0\" width=\"{w}\" height=\"{h}\" preserveAspectRatio=\"xMidYMid meet\"/>")
    };

    // Rasterize layers in parallel — each layer's decode/blit/PNG-encode is independent and only
    // reads &Repo. Order is preserved by par_iter's indexed collect.
    let moved = match &old_meta {
        Some(om) => moved_layers(om, &new_meta),
        None => HashSet::new(),
    };
    let mut layers: Vec<LayerDto> = new_meta
        .layers
        .par_iter()
        .map(|nl| -> Result<LayerDto> {
            let entry_path = format!("{}/layers/{}", new_meta.name, nl.filename);
            let ol = old_meta
                .as_ref()
                .and_then(|m| m.layers.iter().find(|o| layer_id(o) == layer_id(nl)));
            // Every kind of change a matched layer has, in the order the UI ranks them. A layer
            // can have any mix, so this is a list rather than one value.
            let mut changes: Vec<String> = Vec::new();
            let pixels_changed = changed_entries.contains(&entry_path);
            if let Some(o) = ol {
                let id = layer_id(nl);
                for (hit, kind) in [
                    (pixels_changed, "pixels"),
                    (o.visible != nl.visible, "visibility"),
                    (moved.contains(&id), "moved"),
                    (o.opacity != nl.opacity, "opacity"),
                    (o.blend != nl.blend, "blend"),
                    (o.name != nl.name, "renamed"),
                ] {
                    if hit {
                        changes.push(kind.into());
                    }
                }
            }
            let change = if old_meta.is_none() || ol.is_none() {
                "added"
            } else if changes.is_empty() {
                "unchanged"
            } else {
                "modified"
            };
            let prev = match (&old_meta, ol) {
                (Some(om), Some(o)) if changes.iter().any(|c| c != "pixels") => {
                    let parent = o.parent.and_then(|p| om.layers.get(p));
                    Some(PrevLayerDto {
                        name: o.name.clone(),
                        opacity: to_percent(o.opacity),
                        blend_mode: blend_mode(&o.blend),
                        blend_op: o.blend.clone(),
                        visible: o.visible,
                        parent_id: parent.map(layer_id),
                        parent_name: parent.map(|p| p.name.clone()),
                    })
                }
                _ => None,
            };
            // Keep the raster structs (URL + cache key + the PNG when freshly made) around: a
            // modified layer's before/after pixels feed its own change highlight below.
            let after_r = if with_rasters {
                new_src.layer_raster(repo, path, &new_meta.name, &nl.filename, w, h, &tile_cache)?
            } else {
                None
            };
            // A layer whose pixels didn't change looks identical on both sides, even when its
            // visibility or opacity did (the canvas applies those per state, from `prev`). So no
            // separate before raster: its `before` markup reuses `after`, and no diff is needed.
            let before_r = match (with_rasters, pixels_changed, &old_manifest, &old_meta, ol) {
                (true, true, Some(om_manifest), Some(om), Some(o)) => kra::layer_raster(
                    repo,
                    path,
                    om_manifest,
                    &om.name,
                    &o.filename,
                    w,
                    h,
                    &tile_cache,
                )?,
                _ => None,
            };
            let after = after_r.as_ref().map(|r| img(r.url.clone()));
            let after_thumb = after_r.as_ref().and_then(|r| r.thumb.clone()).map(&img);
            let (before, before_thumb) = match change {
                "added" => (None, None),
                _ if !pixels_changed => (after.clone(), after_thumb.clone()),
                _ => (
                    before_r.as_ref().map(|r| img(r.url.clone())),
                    before_r.as_ref().and_then(|r| r.thumb.clone()).map(&img),
                ),
            };
            // Per-layer change highlight — only modified layers with both sides present. Added/
            // removed layers get none (no pair to diff; the row label conveys the change).
            let (diff_image, diff_outline, regions) = match (&before_r, &after_r) {
                (Some(b), Some(a)) if change == "modified" => {
                    let (mask_url, outline, regions) = layer_diff_overlay(repo, b, a);
                    (mask_url.map(&img), outline, regions)
                }
                _ => (None, None, Vec::new()),
            };
            // The region comes from the full-resolution comparison, not the downscaled mask: a
            // one-pixel edit on an A4 canvas can average away below 2048 px, and must still be
            // marked, at a size that can be seen.
            let regions = match pixel_diff.bounds.get(&entry_path) {
                Some(b) if pixels_changed => {
                    let (x, y, rw, rh) = kra::region_with_min_size(*b, w, h);
                    vec![RegionDto {
                        x,
                        y,
                        w: rw,
                        h: rh,
                        label: None,
                    }]
                }
                _ => regions,
            };
            let dto = LayerDto {
                id: layer_id(nl),
                top_level_id: top_level_id(&new_meta, nl),
                parent_id: parent_id(&new_meta, nl),
                name: nl.name.clone(),
                opacity: to_percent(nl.opacity),
                blend_mode: blend_mode(&nl.blend),
                blend_op: nl.blend.clone(),
                change: change.into(),
                changes,
                prev,
                visible: nl.visible,
                layer_type: nl.kind.clone(),
                bounds: kra::layer_bounds(&new_index, &entry_path, w, h)
                    .map(|(x, y, bw, bh)| BoundsDto { x, y, w: bw, h: bh }),
                before,
                after,
                before_thumb,
                after_thumb,
                diff_image,
                diff_outline,
                regions,
            };
            if let Some(cb) = on_layer {
                cb(dto.clone());
            }
            Ok(dto)
        })
        .collect::<Result<Vec<_>>>()?;
    // Layers removed since the parent commit.
    if let (Some(om), Some(om_manifest)) = (&old_meta, &old_manifest) {
        let old_index = om_manifest.tile_index_ref();
        for ol in &om.layers {
            if !new_meta
                .layers
                .iter()
                .any(|nl| layer_id(nl) == layer_id(ol))
            {
                let entry_path = format!("{}/layers/{}", om.name, ol.filename);
                let before_r = if with_rasters {
                    kra::layer_raster(
                        repo,
                        path,
                        om_manifest,
                        &om.name,
                        &ol.filename,
                        w,
                        h,
                        &tile_cache,
                    )?
                } else {
                    None
                };
                let dto = LayerDto {
                    id: layer_id(ol),
                    top_level_id: top_level_id(om, ol),
                    parent_id: parent_id(om, ol),
                    name: ol.name.clone(),
                    opacity: to_percent(ol.opacity),
                    blend_mode: blend_mode(&ol.blend),
                    blend_op: ol.blend.clone(),
                    change: "removed".into(),
                    changes: Vec::new(),
                    prev: None,
                    visible: ol.visible,
                    layer_type: ol.kind.clone(),
                    bounds: kra::layer_bounds(&old_index, &entry_path, w, h)
                        .map(|(x, y, bw, bh)| BoundsDto { x, y, w: bw, h: bh }),
                    before: before_r.as_ref().map(|r| img(r.url.clone())),
                    after: None,
                    before_thumb: before_r.and_then(|r| r.thumb).map(&img),
                    after_thumb: None,
                    diff_image: None,
                    diff_outline: None,
                    regions: Vec::new(),
                };
                if let Some(cb) = on_layer {
                    cb(dto.clone());
                }
                layers.push(dto);
            }
        }
    }
    layers.reverse(); // Krita writes top-first; the UI stacks bottom→top.

    // A layer-subset version has no `mergedimage.png` (see `stage::stage_kra`), so fall back to
    // compositing its layer stack ourselves rather than leave the Composite pane — and the
    // Version Map's thumbnail — blank.
    let after_image = match composite_data_url(repo, new_src.entry_hash("mergedimage.png"), || {
        new_src.entry_bytes(repo, path, "mergedimage.png")
    })? {
        Some(url) => Some(img(url)),
        None => stacked_composite_url(repo, path, new_src, &new_meta, &tile_cache)?.map(&img),
    };
    let before_image = match &old_manifest {
        Some(m) => {
            match composite_data_url(repo, m.entry_hash("mergedimage.png"), || {
                kra::entry_bytes(repo, path, m, "mergedimage.png")
            })? {
                Some(url) => Some(img(url)),
                // Same fallback for the "before" side, so diffing *against* a partial version
                // doesn't show an empty left pane.
                None => match &old_meta {
                    Some(om) => stacked_composite_url(
                        repo,
                        path,
                        &kra::KraSource::Committed(m),
                        om,
                        &tile_cache,
                    )?
                    .map(&img),
                    None => None,
                },
            }
        }
        None => None,
    };
    // Changed-pixel highlight: diff the before/after composites. Rides on this first diff (no
    // dependence on the per-layer raster stream), so the highlight appears with the composite.
    let after_hash = new_src.entry_hash("mergedimage.png");
    let before_hash = old_manifest
        .as_ref()
        .and_then(|m| m.entry_hash("mergedimage.png"));
    let (mask_url, diff_outline) = diff_overlay_parts(
        repo,
        before_hash.as_deref(),
        after_hash.as_deref(),
        || match &old_manifest {
            Some(m) => kra::entry_bytes(repo, path, m, "mergedimage.png"),
            None => Ok(None),
        },
        || new_src.entry_bytes(repo, path, "mergedimage.png"),
    )?;
    let diff_image = mask_url.map(&img);
    let mut regions = Vec::new();
    if let Some((x, y, rw, rh)) = pixel_diff.region {
        regions.push(RegionDto {
            x,
            y,
            w: rw,
            h: rh,
            label: None,
        });
    }

    Ok(ArtDiffDto {
        path: path.to_string(),
        status: status.to_string(),
        width: w.max(0) as u32,
        height: h.max(0) as u32,
        dpi: new_meta.dpi,
        color_model: new_meta.color_model.clone(),
        color_profile: new_meta.color_profile.clone(),
        layers,
        regions,
        before_image,
        after_image,
        diff_image,
        diff_outline,
    })
}

/// Minimal text placeholder for a file (deleted, or a `.kra` we couldn't raster).
fn text_entry(f: &CommittedFile) -> DiffEntryDto {
    DiffEntryDto::Text(TextDiffDto {
        path: f.path.clone(),
        status: f.status.clone(),
        lines: Vec::new(),
    })
}

/// The parent version's manifest for a diff, if it has one.
fn parent_manifest(
    repo: &Repo,
    path: &str,
    old: Option<&CommittedFile>,
) -> Result<Option<std::sync::Arc<kra::KraManifest>>> {
    old.and_then(|o| o.content.as_deref())
        .map(|h| kra::load_manifest(repo, path, h))
        .transpose()
}

/// The visual diff for one file: an art diff (metadata + composite, rasters only when
/// `with_rasters`) for a rasterable `.kra`, else a text placeholder. A failed `.kra` raster
/// degrades to a text entry rather than aborting the whole diff, so one unsupported/broken file
/// can't blank the entire panel.
fn diff_entry(
    repo: &Repo,
    f: &CommittedFile,
    old: Option<&CommittedFile>,
    with_rasters: bool,
) -> Vec<DiffEntryDto> {
    if f.status == "D" {
        return vec![text_entry(f)];
    }
    // Load both manifests once and run both the art diff and the embedded-palette diff off them,
    // so the `.kra` can emit its Art entry plus one Palette entry per changed document palette.
    let Some(manifest) = f
        .content
        .as_deref()
        .and_then(|h| kra::load_manifest(repo, &f.path, h).ok())
    else {
        return vec![text_entry(f)];
    };
    let Ok(old_manifest) = parent_manifest(repo, &f.path, old) else {
        return vec![text_entry(f)];
    };
    let new_src = kra::KraSource::Committed(&manifest);
    let Ok(art) = art_diff_dto(
        repo,
        &f.path,
        &f.status,
        &new_src,
        old_manifest.as_deref(),
        with_rasters,
        None,
    ) else {
        return vec![text_entry(f)];
    };
    let old_src = old_manifest.as_deref().map(kra::KraSource::Committed);
    let mut out = vec![DiffEntryDto::Art(art)];
    out.extend(
        kra_palette_dtos(repo, &f.path, &new_src, old_src.as_ref())
            .into_iter()
            .map(DiffEntryDto::Palette),
    );
    out
}

/// Art diff for a committed `.kra`: load its manifests once, then run the shared builder.
pub fn committed_art_dto(
    repo: &Repo,
    f: &CommittedFile,
    old: Option<&CommittedFile>,
    with_rasters: bool,
    on_layer: Option<&(dyn Fn(LayerDto) + Sync)>,
) -> Result<ArtDiffDto> {
    let hash = f
        .content
        .as_deref()
        .ok_or_else(|| KvcError::NotTracked(format!("{} (no content)", f.path)))?;
    let manifest = kra::load_manifest(repo, &f.path, hash)?;
    let old_manifest = parent_manifest(repo, &f.path, old)?;
    art_diff_dto(
        repo,
        &f.path,
        &f.status,
        &kra::KraSource::Committed(&manifest),
        old_manifest.as_deref(),
        with_rasters,
        on_layer,
    )
}

/// The visual diff for a commit: one entry per changed file. `.kra` files render as art diffs
/// (composite + layer metadata; the heavy per-layer rasters are fetched lazily via `commit_layers`
/// so the panel appears immediately). Everything else is a minimal text entry.
/// Real line/palette diffs for non-.kra files are deferred — the focus is .kra fidelity.
#[tauri::command]
pub async fn commit_diff(
    path: String,
    commit_id: String,
) -> std::result::Result<Vec<DiffEntryDto>, String> {
    run_heavy(move || {
        let root = Path::new(&path);
        read_consistent(root, || {
            let repo = Repo::open(root)?;
            // Register only after the open succeeds, so a failed open never adds anything to
            // the kvcimg scheme's allowlist.
            register_served_repo(&repo.store.to_string_lossy());
            let commit = repo
                .commits
                .iter()
                .find(|c| c.id == commit_id)
                .cloned()
                .ok_or_else(|| KvcError::NoCommit(commit_id.clone()))?;
            let parent_tree = commit
                .parents
                .first()
                .and_then(|p| commit::tree_at_commit(&repo.commits, p))
                .unwrap_or_default();

            Ok(commit
                .files
                .iter()
                .flat_map(|f| diff_entry(&repo, f, parent_tree.get(&f.path), false))
                .collect())
        })
    })
    .await
}

/// The per-layer rasters (before/after) for one `.kra` file in a commit — the expensive part of
/// the diff, loaded on demand after `commit_diff` has already shown the composite + layer list.
/// Each layer is **streamed** through `on_layer` the moment its rasters finish (out of order —
/// the frontend merges by layer id); the command resolving means every layer has been sent.
/// Sends nothing if the file isn't a rasterable `.kra` in that commit.
#[tauri::command]
pub async fn commit_layers(
    path: String,
    commit_id: String,
    file: String,
    on_layer: tauri::ipc::Channel<LayerDto>,
) -> std::result::Result<(), String> {
    run_heavy(move || {
        let repo = Repo::open(Path::new(&path))?;
        // Register only after the open succeeds, so a failed open never adds anything to the
        // kvcimg scheme's allowlist.
        register_served_repo(&repo.store.to_string_lossy());
        let commit = repo
            .commits
            .iter()
            .find(|c| c.id == commit_id)
            .cloned()
            .ok_or_else(|| KvcError::NoCommit(commit_id.clone()))?;
        let Some(f) = commit.files.iter().find(|f| f.path == file) else {
            return Ok(());
        };
        if !f.is_kra || f.status == "D" {
            return Ok(());
        }
        let parent_tree = commit
            .parents
            .first()
            .and_then(|p| commit::tree_at_commit(&repo.commits, p))
            .unwrap_or_default();
        committed_art_dto(
            &repo,
            f,
            parent_tree.get(&file),
            true,
            Some(&|dto| {
                let _ = on_layer.send(dto);
            }),
        )?;
        // Off the UI's critical path (all layers already streamed) and rate-limited inside.
        crate::raster::cache_prune_throttled(&repo.cache_dir(), repo.config.cache_max_bytes);
        Ok(())
    })
    .await
}

/// Last-committed entry for `file` (the "before" side of a working diff), if any.
/// Head = the current branch tip, not `commits.last()` — after a switch the newest
/// commit in the vec can belong to another branch.
fn last_committed(repo: &Repo, file: &str) -> Option<CommittedFile> {
    repo.branches
        .tip()
        .and_then(|head| commit::tree_at_commit(&repo.commits, head))
        .and_then(|tree| tree.get(file).cloned())
}

/// The working `.kra` last parsed by [`parsed_working`], and what identified the bytes it was
/// parsed from.
struct ParsedWorking {
    path: PathBuf,
    size: u64,
    mtime: u64,
    low_memory: bool,
    kra: std::sync::Arc<kra::WorkingKra>,
}

static WORKING: std::sync::Mutex<Option<ParsedWorking>> = std::sync::Mutex::new(None);

/// How long a parse kept for `working_layers` waits to be taken. It normally is within
/// milliseconds; this leaves room for a wait behind the other heavy commands.
pub const WORKING_PARSE_TTL: std::time::Duration = std::time::Duration::from_secs(10);

/// The working `.kra` at `abs`, parsed — shared between the two commands a Changes refresh makes:
/// `working_diff`, then `working_layers`. Each read the painting, inflated every entry and hashed
/// every tile on its own, back to back (255 ms apiece on a 105 MB painting). `last` is the second
/// of the pair: it takes the parse and lets go of it, so a whole document isn't kept resident
/// between refreshes.
///
/// Keyed by size + mtime as stat'ed before the read, the scan's own fast-path rule: a rewrite
/// inside the same timestamp tick would be missed, at worst for one refresh of a diff view, never
/// stored data. `working_layers` doesn't always follow — returning to Changes serves the layers
/// from the frontend's cache, and a painting that can't be diffed never asks for them — so an
/// untaken parse goes after [`WORKING_PARSE_TTL`] rather than staying, a painting's worth of
/// memory, until the next refresh.
fn parsed_working(
    abs: &Path,
    low_memory: bool,
    last: bool,
) -> Result<std::sync::Arc<kra::WorkingKra>> {
    let meta = std::fs::metadata(abs).map_err(|e| crate::error::io_at(abs, e))?;
    let (size, mtime) = crate::repo::size_mtime(&meta);
    {
        let mut slot = WORKING.lock().unwrap();
        let hit = slot.as_ref().is_some_and(|p| {
            p.path == abs && (p.size, p.mtime) == (size, mtime) && p.low_memory == low_memory
        });
        if hit {
            return Ok(if last {
                slot.take().expect("just matched").kra
            } else {
                slot.as_ref().expect("just matched").kra.clone()
            });
        }
    }
    let bytes = std::fs::read(abs).map_err(|e| crate::error::io_at(abs, e))?;
    let parsed = std::sync::Arc::new(kra::parse_working(&bytes, low_memory)?);
    drop(bytes);
    *WORKING.lock().unwrap() = (!last).then(|| ParsedWorking {
        path: abs.to_path_buf(),
        size,
        mtime,
        low_memory,
        kra: parsed.clone(),
    });
    if !last {
        // A `Weak`, so waiting doesn't keep alive a parse `working_layers` took and dropped. It
        // does keep the allocation, so no later parse can land at the address compared below.
        // A thread that can't be spawned only means the parse stays until the next refresh.
        let kept = std::sync::Arc::downgrade(&parsed);
        let _ = std::thread::Builder::new().spawn(move || {
            std::thread::sleep(WORKING_PARSE_TTL);
            let mut slot = WORKING.lock().unwrap();
            if slot
                .as_ref()
                .is_some_and(|p| std::ptr::eq(std::sync::Arc::as_ptr(&p.kra), kept.as_ptr()))
            {
                *slot = None;
            }
        });
    }
    Ok(parsed)
}

/// Working-tree art diff for `working_layers`. Parses the working `.kra` **in memory**
/// (`parse_working`) — viewing a diff never touches the object store: no bsdiff, no chain
/// reconstructs, no writes. `None` old side (untracked file or empty history) yields an all-"added"
/// diff.
fn working_art_dto(
    repo: &Repo,
    file: &str,
    with_rasters: bool,
    on_layer: Option<&(dyn Fn(LayerDto) + Sync)>,
) -> Result<ArtDiffDto> {
    let abs = crate::repo::safe_join(&repo.root, file)?;
    let working = parsed_working(&abs, repo.config.low_memory_diff, true)?;
    let old = last_committed(repo, file);
    let status = if old.is_some() { "M" } else { "A" };
    let old_manifest = parent_manifest(repo, file, old.as_ref())?;
    art_diff_dto(
        repo,
        file,
        status,
        &kra::KraSource::Working(&working),
        old_manifest.as_deref(),
        with_rasters,
        on_layer,
    )
}

/// The visual diff for a single working-tree file vs its last committed version. Read-only:
/// the working `.kra` is diffed straight from memory, nothing is staged into the store.
#[tauri::command]
pub async fn working_diff(
    path: String,
    file: String,
) -> std::result::Result<Vec<DiffEntryDto>, String> {
    run_heavy(move || {
        let root = Path::new(&path);
        read_consistent(root, || {
            let repo = Repo::open(root)?;
            // Register only after the open succeeds, so a failed open never adds anything to
            // the kvcimg scheme's allowlist.
            register_served_repo(&repo.store.to_string_lossy());
            // Parse the working `.kra` once, then run the art diff and the embedded-palette diff
            // off the same source (mirrors `diff_entry`'s committed path). The parse is kept for
            // the `working_layers` call that follows (see `parsed_working`).
            let art_text = || {
                text_entry(&CommittedFile {
                    path: file.clone(),
                    status: "M".into(),
                    content: None,
                    is_kra: true,
                    file_hash: None,
                    original_size: 0,
                })
            };
            let abs = crate::repo::safe_join(&repo.root, &file)?;
            let Ok(working) = parsed_working(&abs, repo.config.low_memory_diff, false) else {
                return Ok(vec![art_text()]);
            };
            let new_src = kra::KraSource::Working(&working);
            let old = last_committed(&repo, &file);
            let status = if old.is_some() { "M" } else { "A" };
            let Ok(old_manifest) = parent_manifest(&repo, &file, old.as_ref()) else {
                return Ok(vec![art_text()]);
            };
            let Ok(art) = art_diff_dto(
                &repo,
                &file,
                status,
                &new_src,
                old_manifest.as_deref(),
                false,
                None,
            ) else {
                return Ok(vec![art_text()]);
            };
            let old_src = old_manifest.as_deref().map(kra::KraSource::Committed);
            let mut out = vec![DiffEntryDto::Art(art)];
            out.extend(
                kra_palette_dtos(&repo, &file, &new_src, old_src.as_ref())
                    .into_iter()
                    .map(DiffEntryDto::Palette),
            );
            Ok(out)
        })
    })
    .await
}

/// The per-layer rasters for a single working-tree `.kra` file (working copy vs its last committed
/// version) — the lazy counterpart to `working_diff`, mirroring `commit_layers` (streamed the
/// same way: one `on_layer` message per finished layer, out of order).
#[tauri::command]
pub async fn working_layers(
    path: String,
    file: String,
    on_layer: tauri::ipc::Channel<LayerDto>,
) -> std::result::Result<(), String> {
    run_heavy(move || {
        if !file.to_lowercase().ends_with(".kra") {
            return Ok(());
        }
        let repo = Repo::open(Path::new(&path))?;
        // Register only after the open succeeds, so a failed open never adds anything to the
        // kvcimg scheme's allowlist.
        register_served_repo(&repo.store.to_string_lossy());
        working_art_dto(
            &repo,
            &file,
            true,
            Some(&|dto| {
                let _ = on_layer.send(dto);
            }),
        )?;
        // Off the UI's critical path (all layers already streamed) and rate-limited inside.
        crate::raster::cache_prune_throttled(&repo.cache_dir(), repo.config.cache_max_bytes);
        Ok(())
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::{palette_logical_key, read_consistent};

    #[test]
    fn read_consistent_retries_when_a_write_lands_mid_read() {
        let dir = tempfile::tempdir().unwrap();
        let root = &dir.path().join("art.kra");
        std::fs::write(root, b"placeholder").unwrap();
        crate::repo::Repo::init(root).unwrap();

        let calls = std::cell::Cell::new(0u32);
        let result = read_consistent(root, || {
            let n = calls.get();
            calls.set(n + 1);
            if n == 0 {
                // Simulate a concurrent writer landing mid-read: a real generation bump, so
                // the after-check sees it moved and retries.
                let mut r = crate::repo::Repo::open(root).unwrap();
                r.save_branches().unwrap();
            }
            Ok(n)
        });
        assert_eq!(result.unwrap(), 1, "must retry once the race is detected");
        assert_eq!(calls.get(), 2, "exactly one retry, not more");
    }

    #[test]
    fn read_consistent_gives_up_after_max_attempts_and_returns_last_result() {
        let dir = tempfile::tempdir().unwrap();
        let root = &dir.path().join("art.kra");
        std::fs::write(root, b"placeholder").unwrap();
        crate::repo::Repo::init(root).unwrap();

        let calls = std::cell::Cell::new(0u32);
        let result = read_consistent(root, || {
            let n = calls.get();
            calls.set(n + 1);
            // Always race: every attempt sees a fresh write, so before != after every time.
            let mut r = crate::repo::Repo::open(root).unwrap();
            r.save_branches().unwrap();
            Ok(n)
        });
        // Bounded retries, then gives up and returns the last attempt's result rather than
        // looping forever or erroring the caller over a benign race.
        assert_eq!(calls.get(), 3);
        assert_eq!(result.unwrap(), 2);
    }

    #[test]
    fn palette_logical_key_collapses_format_and_version_duplicates() {
        // The real files Krita packs for one palette all fold to a single key.
        assert_eq!(
            palette_logical_key("test-file/palettes/sun-set.gpl"),
            "sun-set"
        );
        assert_eq!(
            palette_logical_key("test-file/palettes/sun-set.0006.kpl"),
            "sun-set"
        );
        // A different palette keeps its own identity.
        assert_eq!(
            palette_logical_key("test-file/palettes/godscrown.gpl"),
            "godscrown"
        );
        // A dotted name without a numeric version segment is preserved.
        assert_eq!(palette_logical_key("palettes/My.Palette.kpl"), "my.palette");
    }
}
