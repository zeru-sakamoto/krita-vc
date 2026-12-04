//! Commit orchestration and file restoration. `commit_snapshot` scans the working tree, stores
//! each change through the .kra engine, records a commit, and flushes state. `file_at_commit`
//! rebuilds a file's exact bytes from any commit.

use crate::error::{io_at, KvcError, Result};
use crate::repo::{hash_bytes, safe_join, Commit, CommittedFile, Repo, TrackedFile};
use crate::{kra, scan};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;

/// Commit every working-tree change. Returns the new commit (or `Nothing` if clean).
pub fn commit_snapshot(repo: &mut Repo, message: &str, author: &str) -> Result<Commit> {
    commit_selected(repo, message, author, None, None)
}

/// Commit working-tree changes, optionally restricted to `only` (relative paths) — files outside
/// that set are left dirty, uncommitted. `None` commits everything, matching [`commit_snapshot`].
/// Errors `Nothing` if the selected set has no changes.
///
/// `layers` narrows the commit *within* the tracked `.kra`: it holds the **top-level** layer ids
/// (see `stage::layer_key`) the artist ticked, and every other changed layer is reverted to its
/// committed form in the version that gets stored. The working file on disk is never touched, so
/// the unticked layers stay uncommitted and the artwork scans dirty afterwards — which is the
/// whole point, and is why [`store_change`] must not record the on-disk size/mtime for one of
/// these (see `scan::ScanChange::partial`).
pub fn commit_selected(
    repo: &mut Repo,
    message: &str,
    author: &str,
    only: Option<&[String]>,
    layers: Option<&[String]>,
) -> Result<Commit> {
    // `save()` would refuse anyway; refusing here skips storing the whole document first.
    repo.ensure_writable()?;
    let started = std::time::Instant::now();
    // `keep_bytes`: changed files hand their just-read buffers straight to the commit below
    // (budgeted — see `scan::RETAIN_BUDGET`), so a big .kra isn't read twice per commit.
    let mut changes = scan::scan_detailed(repo, true)?;
    if let Some(only) = only {
        changes.retain(|c| only.iter().any(|p| p == &c.rel));
    }
    if changes.is_empty() {
        return Err(KvcError::Nothing);
    }

    // Tree at the current tip, so each .kra commit can hand its previous manifest to
    // `commit_kra` and skip re-inflating unchanged zip entries.
    let prev_tree = current_tree(repo);

    if let Some(sel) = layers {
        stage_changes(repo, &mut changes, &prev_tree, sel)?;
    }

    // No free-space precheck here: a commit writes only the objects that changed, often a few
    // MB of a 1 GB painting, so it's sized where those are known (`commit_prepared_batch`).

    // Counted as objects are written, for the storage report (`Commit::stored_bytes`).
    repo.added_bytes = 0;
    let mut files = Vec::new();
    for change in changes {
        let rel = change.rel.clone();
        let partial = change.partial;
        let (record, tracked) = store_change(repo, change, &prev_tree)?;
        // A layer-subset commit can synthesize a document that matches the one already committed
        // — the artist ticked only layers that hadn't actually moved. Byte-comparing the two
        // archives would be wrong (each is an independent rebuild, so the zip bytes differ even
        // when the content is identical); the `.kra` manifest hash *is* content-derived, so an
        // unchanged document dedups straight back to the previous commit's. Nothing was written
        // to reach this point either — every stream deduped — and `repo.save()` hasn't run.
        if partial
            && record.content.is_some()
            && prev_tree.get(&rel).and_then(|f| f.content.as_deref()) == record.content.as_deref()
        {
            continue;
        }
        match tracked {
            Some(tf) => {
                repo.index.files.insert(rel, tf);
            }
            None => {
                repo.index.files.remove(&rel);
            }
        }
        files.push(record);
    }
    if files.is_empty() {
        return Err(KvcError::Nothing);
    }

    // The shards go to disk now rather than inside `save()`, so their write lands in the time.
    repo.flush_chains()?;
    let duration_ms = started.elapsed().as_millis() as u64;

    let timestamp = crate::repo::now_iso();
    let parents: Vec<String> = repo
        .branches
        .tip()
        .map(|t| vec![t.to_string()])
        .unwrap_or_default();
    let id = commit_id(&timestamp, message, &parents, &files);

    let commit = Commit {
        id: id.clone(),
        hash: id.clone(),
        message: message.to_string(),
        author: author.to_string(),
        timestamp,
        parents,
        branch: repo.branches.current.clone(),
        files,
        restored_from: None,
        stored_bytes: Some(repo.added_bytes),
        duration_ms: Some(duration_ms),
    };
    repo.commits.push(commit.clone());
    repo.branches.set_tip(&id);
    repo.save()?;
    Ok(commit)
}

/// Rewrite each `.kra` change so it carries the **synthesized** document holding only the ticked
/// layers, instead of the bytes on disk. Everything downstream — `store_change`, `commit_kra`, the
/// manifest, the index — then works on that synthesized document with no further special-casing.
///
/// Whether the staged document actually differs from what's already committed is *not* decided
/// here — see the manifest-hash check in [`commit_selected`]. The two archives are independent
/// rebuilds, so their bytes never match even when their content is identical.
///
/// Refuses a first version (`U`): there is no committed side to revert the unticked layers to, so
/// "some of the layers" has no meaning yet.
fn stage_changes(
    repo: &Repo,
    changes: &mut [scan::ScanChange],
    prev_tree: &BTreeMap<String, CommittedFile>,
    selected: &[String],
) -> Result<()> {
    let keep: HashSet<String> = selected.iter().cloned().collect();

    for change in changes.iter_mut() {
        let is_kra = change.rel.to_lowercase().ends_with(".kra");
        if !is_kra || change.status == "D" {
            continue;
        }
        if change.status == "U" {
            return Err(KvcError::StageFailed(
                "this is the first version of the artwork — save all of it once, then you can \
                 choose layers"
                    .into(),
            ));
        }
        let Some(prev) = prev_tree.get(&change.rel).filter(|f| f.is_kra) else {
            return Err(KvcError::StageFailed(
                "no saved version to compare against — save the whole artwork once first".into(),
            ));
        };

        let abs = safe_join(&repo.root, &change.rel)?;
        let working = match change.bytes.take() {
            Some(b) => b,
            None => std::fs::read(&abs).map_err(|e| io_at(&abs, e))?,
        };
        // The committed side of the revert — rebuilt from the store, but only the entries the
        // staging will actually read (`maindoc.xml` plus the reverted layers' data files). This
        // used to be a full `reconstruct_kra` of the whole document, which was the single largest
        // cost of a partial commit and mostly thrown away. Whole-artwork commits never reach here.
        let content = prev.content.as_deref().ok_or_else(|| {
            KvcError::StageFailed("the saved version has no content to compare against".into())
        })?;
        let committed =
            crate::stage::committed_subset(repo, &change.rel, content, &working, &keep)?;

        let synth = crate::stage::stage_kra(&working, &committed, &keep)?;
        drop(working);
        change.size = synth.len() as u64;
        change.hash = hash_bytes(&synth);
        change.bytes = Some(synth);
        change.partial = true;
    }
    Ok(())
}

/// Store one scanned change's content and describe it as a [`CommittedFile`], plus the
/// [`TrackedFile`] the caller *may* record for it (`None` for a deletion, which un-tracks).
///
/// The index write is the caller's choice on purpose. A commit applies it; [`crate::stash`] must
/// **not** — the index means "committed head", and a stash doesn't commit anything. If a stash
/// recorded the stashed content's hash there, the revert that immediately follows would scan the
/// file as clean and do nothing, so the set-aside would silently fail to clear the tree.
///
/// Takes `change` by value: its `bytes` are moved into the store, so the whole `.kra` buffer the
/// scan already read is reused rather than cloned (cf. [`scan::RETAIN_BUDGET`]).
pub(crate) fn store_change(
    repo: &mut Repo,
    change: scan::ScanChange,
    prev_tree: &BTreeMap<String, CommittedFile>,
) -> Result<(CommittedFile, Option<TrackedFile>)> {
    let scan::ScanChange {
        rel,
        status,
        hash,
        size,
        mtime,
        bytes,
        partial,
    } = change;
    if status == "D" {
        return Ok((
            CommittedFile {
                path: rel,
                status: "D".into(),
                content: None,
                is_kra: false,
                file_hash: None,
                original_size: 0,
            },
            None,
        ));
    }

    // Reuse the scan's buffer when it kept one; only over-budget files pay a re-read.
    // Route through safe_join like every other on-disk path: `rel` is scan-derived and trusted,
    // but this keeps the allow-list the single way a relpath becomes a filesystem path.
    let abs = crate::repo::safe_join(&repo.root, &rel)?;
    let bytes = match bytes {
        Some(b) => b,
        None => std::fs::read(&abs).map_err(|e| io_at(&abs, e))?,
    };
    // A store tracks one `.kra` (`Repo::init` refuses anything else), so every change is one.
    let is_kra = true;
    let prev = prev_tree
        .get(&rel)
        .and_then(|f| f.content.as_deref())
        .and_then(|h| kra::load_manifest(repo, &rel, h).ok());
    let content = kra::commit_kra(repo, &rel, &bytes, prev.as_deref())?;
    drop(bytes);

    // On a partial (layer-subset) commit the committed content is *not* what's on disk, so the
    // working file must keep scanning dirty — but it must do so *cheaply*. The `partial` flag says
    // so outright, which lets `scan_detailed` answer "modified" from a `stat`; the alternative
    // (zeroing size+mtime to disarm its fast path) made every later scan re-read and re-hash the
    // whole document, and `kvc status` is on the Krita docker's 1.5s poll.
    //
    // `hash` stays the *synthesized* hash, deliberately: if a scan does fall through to a full
    // read (a same-tick rewrite trips the racy-clean guard), it must still come out "M".
    // `size`/`mtime` are re-stat'ed rather than taken from the change, whose `size` was replaced
    // with the synthesized archive's by `stage_changes`.
    let (disk_size, disk_mtime) = if partial {
        std::fs::metadata(&abs)
            .map(|m| crate::repo::size_mtime(&m))
            .unwrap_or((0, 0))
    } else {
        (size, mtime)
    };
    let tracked = TrackedFile {
        hash: hash.clone(),
        is_kra,
        size: disk_size,
        mtime: disk_mtime,
        partial,
    };
    let record = CommittedFile {
        path: rel,
        status: if status == "U" {
            "A".into()
        } else {
            "M".into()
        },
        content: Some(content),
        is_kra,
        file_hash: Some(hash),
        original_size: size,
    };
    Ok((record, Some(tracked)))
}

/// Reconstruct the exact bytes of `relpath` as recorded in commit `commit_id`.
pub fn file_at_commit(repo: &Repo, relpath: &str, commit_id: &str) -> Result<Vec<u8>> {
    kra::reconstruct_kra(repo, relpath, content_at_commit(repo, relpath, commit_id)?)
}

/// The content (manifest) hash `relpath` had in commit `commit_id`.
pub fn content_at_commit<'a>(repo: &'a Repo, relpath: &str, commit_id: &str) -> Result<&'a str> {
    let commit = repo
        .commits
        .iter()
        .find(|c| c.id == commit_id)
        .ok_or_else(|| KvcError::NoCommit(commit_id.to_string()))?;
    let file = commit
        .files
        .iter()
        .find(|f| f.path == relpath)
        .ok_or_else(|| KvcError::NotTracked(relpath.to_string()))?;
    file.content
        .as_deref()
        .ok_or_else(|| KvcError::NotTracked(format!("{relpath} (deleted in this commit)")))
}

/// Effective tree state (path -> committed entry) as of `commit_id`, or `None` if unknown.
///
/// Commits store only their *changed* files, and each commit's `files` is by invariant the
/// exact diff against its **first parent** (merge commits record the full merged-result diff
/// vs their first parent). So the tree is a fold along the first-parent chain, root -> commit;
/// second parents exist only for graph drawing and reachability.
pub fn tree_at_commit(
    commits: &[Commit],
    commit_id: &str,
) -> Option<BTreeMap<String, CommittedFile>> {
    let by_id: HashMap<&str, &Commit> = commits.iter().map(|c| (c.id.as_str(), c)).collect();
    let mut chain: Vec<&Commit> = Vec::new();
    let mut cur = *by_id.get(commit_id)?;
    loop {
        chain.push(cur);
        match cur.parents.first() {
            Some(p) => cur = by_id.get(p.as_str())?,
            None => break,
        }
    }
    let mut tree = BTreeMap::new();
    for c in chain.iter().rev() {
        for f in &c.files {
            if f.status == "D" {
                tree.remove(&f.path);
            } else {
                tree.insert(f.path.clone(), f.clone());
            }
        }
    }
    Some(tree)
}

/// Every commit id reachable from `tip` (inclusive) over the full parent set.
pub fn ancestors(commits: &[Commit], tip: &str) -> HashSet<String> {
    let by_id: HashMap<&str, &Commit> = commits.iter().map(|c| (c.id.as_str(), c)).collect();
    let mut seen = HashSet::new();
    let mut queue = vec![tip.to_string()];
    while let Some(id) = queue.pop() {
        if !seen.insert(id.clone()) {
            continue;
        }
        if let Some(c) = by_id.get(id.as_str()) {
            queue.extend(c.parents.iter().cloned());
        }
    }
    seen
}

/// Tree of the current branch tip (empty for a branch with no commits).
pub fn current_tree(repo: &Repo) -> BTreeMap<String, CommittedFile> {
    repo.branches
        .tip()
        .and_then(|t| tree_at_commit(&repo.commits, t))
        .unwrap_or_default()
}

/// The content (manifest) hash a committed file entry records.
fn content_of(f: &CommittedFile) -> Result<&str> {
    f.content
        .as_deref()
        .ok_or_else(|| KvcError::NotTracked(format!("{} (no content)", f.path)))
}

/// Reconstruct a committed file's exact bytes from its manifest.
pub(crate) fn bytes_of(repo: &Repo, f: &CommittedFile) -> Result<Vec<u8>> {
    kra::reconstruct_kra(repo, &f.path, content_of(f)?)
}

/// Rebuild a committed file straight into `abs` (atomically, never held whole in memory) and
/// return the blake3 of what landed, for the index — a `.kra`'s stored `content` is its manifest's
/// hash, not the archive's.
pub(crate) fn write_committed(repo: &Repo, f: &CommittedFile, abs: &Path) -> Result<String> {
    let content = content_of(f)?;
    crate::repo::write_file_atomic_with(abs, |out| {
        kra::write_kra(repo, &f.path, content, out)?;
        Ok(())
    })
}

/// Write `target`'s bytes for one file into `abs`, incrementally when possible: for a `.kra` whose
/// current committed version is on disk (materialize runs only on a clean tree), unchanged
/// entries/tiles are lifted straight from the working file instead of replayed from the object
/// store ([`kra::materialize_kra_into`]). Any failure falls back to the full store rebuild — the
/// failed attempt's temp is gone by then and the working file untouched. Returns the new file's
/// hash.
fn write_restored(
    repo: &Repo,
    target: &CommittedFile,
    current: Option<&CommittedFile>,
    abs: &Path,
) -> Result<String> {
    if let (Some(th), Some(ch)) = (
        target.content.as_deref(),
        current.and_then(|c| c.content.as_deref()),
    ) {
        let incremental = crate::repo::write_file_atomic_with(abs, |out| {
            // Read through a handle that closes before the temp is renamed over the file.
            let working = std::fs::File::open(abs).map_err(|e| io_at(abs, e))?;
            kra::materialize_kra_into(repo, &target.path, th, ch, working, out)?;
            Ok(())
        });
        if let Ok(hash) = incremental {
            return Ok(hash);
        }
    }
    write_committed(repo, target, abs)
}

/// Make the working tree **and index** match `target`, rewriting only files whose committed
/// `content` hash differs from `current` — the fast-switch path: unchanged files are never
/// read, reconstructed, or rewritten (their index entries carry over untouched, so size/mtime
/// stay valid for the scanner).
pub fn materialize_tree(
    repo: &mut Repo,
    current: &BTreeMap<String, CommittedFile>,
    target: &BTreeMap<String, CommittedFile>,
) -> Result<()> {
    // Before the first file is rewritten: a switch, merge or new branch on a damaged history
    // would change the artwork and then be refused at the save, leaving the two out of step.
    repo.ensure_writable()?;
    let needed: u64 = target
        .iter()
        .filter(|(path, f)| current.get(*path).map(|c| &c.content) != Some(&f.content))
        .map(|(_, f)| f.original_size)
        .sum();
    // The artwork's drive, which is where these temp files land — not the store's, which a
    // custom store root puts somewhere else.
    crate::diskspace::check_available(&repo.root, needed)?;
    // These bytes become the artist's files, so pay for the hash check (see `Repo::verify_reads`).
    repo.verify_reads = true;
    for (path, f) in target {
        if current.get(path).map(|c| &c.content) == Some(&f.content) {
            continue;
        }
        let abs = safe_join(&repo.root, path)?;
        if let Some(parent) = abs.parent() {
            std::fs::create_dir_all(parent).map_err(|e| io_at(parent, e))?;
        }
        let hash = write_restored(repo, f, current.get(path), &abs)?;
        let (size, mtime) = std::fs::metadata(&abs)
            .map(|m| crate::repo::size_mtime(&m))
            .unwrap_or((0, 0));
        repo.index.files.insert(
            path.clone(),
            TrackedFile {
                hash,
                is_kra: f.is_kra,
                size,
                mtime,
                partial: false,
            },
        );
    }
    for path in current.keys() {
        if !target.contains_key(path) {
            let abs = safe_join(&repo.root, path)?;
            if abs.exists() {
                std::fs::remove_file(&abs).map_err(|e| io_at(&abs, e))?;
            }
            repo.index.files.remove(path);
        }
    }
    Ok(())
}

/// Return the working tree to its state at `commit_id`, then record that as a **new** commit
/// on the current branch (non-destructive and reversible). Errors `NoCommit` if the id is
/// unknown, or `Nothing` if the tree already matches.
///
/// The commit is synthesized directly from the target-vs-current tree diff: every restored
/// file's content hash is already recorded in the target tree, so re-scanning and re-running
/// the whole `.kra` decompose (`commit_snapshot`) just to rediscover those hashes doubled the
/// rollback cost. The diff vs the current tip is exactly the first-parent invariant a commit's
/// `files` must satisfy, and zero new objects are needed — everything is already stored.
///
/// If `commit_id` is the current tip, there's nothing new to record — delegates to
/// [`discard_to_tip`] to discard uncommitted changes instead.
pub fn rollback_to_commit(repo: &mut Repo, commit_id: &str, author: &str) -> Result<Commit> {
    if repo.branches.tip() == Some(commit_id) {
        return discard_to_tip(repo, commit_id);
    }
    repo.ensure_writable()?;
    let target = tree_at_commit(&repo.commits, commit_id)
        .ok_or_else(|| KvcError::NoCommit(commit_id.to_string()))?;
    let current = current_tree(repo);
    let needed: u64 = target
        .iter()
        .filter(|(path, f)| current.get(*path).map(|c| &c.content) != Some(&f.content))
        .map(|(_, f)| f.original_size)
        .sum();
    // The artwork's drive, where the temp copies land (see `materialize_tree`).
    crate::diskspace::check_available(&repo.root, needed)?;
    // These bytes become the artist's files, so pay for the hash check (see `Repo::verify_reads`).
    repo.verify_reads = true;

    let mut files: Vec<CommittedFile> = Vec::new();

    // Materialize and record only what differs, updating the index as we go (fresh size/mtime
    // keep the scanner's fast path valid, exactly like `materialize_tree`).
    for (path, f) in &target {
        if current.get(path).map(|c| &c.content) == Some(&f.content) {
            continue;
        }
        let abs = safe_join(&repo.root, path)?;
        if let Some(parent) = abs.parent() {
            std::fs::create_dir_all(parent).map_err(|e| io_at(parent, e))?;
        }
        let hash = write_restored(repo, f, current.get(path), &abs)?;
        let (size, mtime) = std::fs::metadata(&abs)
            .map(|m| crate::repo::size_mtime(&m))
            .unwrap_or((0, 0));
        repo.index.files.insert(
            path.clone(),
            TrackedFile {
                hash: hash.clone(),
                is_kra: f.is_kra,
                size,
                mtime,
                partial: false,
            },
        );
        files.push(CommittedFile {
            path: path.clone(),
            status: if current.contains_key(path) {
                "M".into()
            } else {
                "A".into()
            },
            content: f.content.clone(),
            is_kra: f.is_kra,
            file_hash: Some(hash),
            original_size: size,
        });
    }
    // Remove currently-tracked files that didn't exist at the target commit.
    for path in repo.index.files.keys().cloned().collect::<Vec<_>>() {
        if !target.contains_key(&path) {
            let abs = safe_join(&repo.root, &path)?;
            if abs.exists() {
                std::fs::remove_file(&abs).map_err(|e| io_at(&abs, e))?;
            }
            repo.index.files.remove(&path);
        }
    }
    // Deletions recorded against the first-parent tree only (the fold invariant).
    for (path, cf) in &current {
        if !target.contains_key(path) {
            files.push(CommittedFile {
                path: path.clone(),
                status: "D".into(),
                content: None,
                is_kra: cf.is_kra,
                file_hash: None,
                original_size: 0,
            });
        }
    }

    if files.is_empty() {
        return Err(KvcError::Nothing);
    }

    let message = format!("Restored to {}", version_label(repo, commit_id));
    let timestamp = crate::repo::now_iso();
    let parents: Vec<String> = repo
        .branches
        .tip()
        .map(|t| vec![t.to_string()])
        .unwrap_or_default();
    let id = self::commit_id(&timestamp, &message, &parents, &files);
    let commit = Commit {
        id: id.clone(),
        hash: id.clone(),
        message,
        author: author.to_string(),
        timestamp,
        parents,
        branch: repo.branches.current.clone(),
        files,
        restored_from: Some(commit_id.to_string()),
        // Everything a rollback records is already stored.
        stored_bytes: Some(0),
        duration_ms: None,
    };
    repo.commits.push(commit.clone());
    repo.branches.set_tip(&id);
    repo.save()?;
    Ok(commit)
}

/// Discard uncommitted changes, restoring the working tree (and index) to `tip_id` — no new
/// commit. When `paths` is `Some`, only those relative paths are touched (e.g. so the frontend
/// can discard everything except files it's marked "staged" — staging has no backend concept of
/// its own); `None` discards every dirty file. Errors `Nothing` if nothing in scope is dirty.
///
/// Uses the real on-disk scan ([`scan::scan_detailed`]), unlike `current_tree` above which is
/// derived from committed history and would trivially equal `tip_id`'s own tree. Rewrites go
/// through [`write_committed`] (full store rebuild), not the incremental [`write_restored`] path — that
/// path trusts the on-disk file as a diff base, which doesn't hold for the dirty file being
/// discarded.
pub fn discard_working_changes(
    repo: &mut Repo,
    tip_id: &str,
    paths: Option<&[String]>,
) -> Result<()> {
    repo.ensure_writable()?;
    let target = tree_at_commit(&repo.commits, tip_id)
        .ok_or_else(|| KvcError::NoCommit(tip_id.to_string()))?;
    let dirty = scan::scan_detailed(repo, false)?;
    let selected: Vec<&scan::ScanChange> = match paths {
        Some(only) => dirty
            .iter()
            .filter(|c| only.iter().any(|p| p == &c.rel))
            .collect(),
        None => dirty.iter().collect(),
    };
    if selected.is_empty() {
        return Err(KvcError::Nothing);
    }
    let selected_count = selected.len();
    // These bytes become the artist's files, so pay for the hash check (see `Repo::verify_reads`).
    repo.verify_reads = true;

    for change in selected {
        let abs = safe_join(&repo.root, &change.rel)?;
        if change.status == "U" {
            // Never committed — discarding it means it goes away.
            if abs.exists() {
                std::fs::remove_file(&abs).map_err(|e| io_at(&abs, e))?;
            }
            continue;
        }
        // "M" or "D": rewrite from the committed store.
        let f = target
            .get(&change.rel)
            .ok_or_else(|| KvcError::NotTracked(change.rel.clone()))?;
        if let Some(parent) = abs.parent() {
            std::fs::create_dir_all(parent).map_err(|e| io_at(parent, e))?;
        }
        let hash = write_committed(repo, f, &abs)?;
        let (size, mtime) = std::fs::metadata(&abs)
            .map(|m| crate::repo::size_mtime(&m))
            .unwrap_or((0, 0));
        repo.index.files.insert(
            change.rel.clone(),
            TrackedFile {
                hash,
                is_kra: f.is_kra,
                size,
                mtime,
                partial: false,
            },
        );
    }
    repo.save()?;
    let _ = crate::ops_log::append(
        repo,
        "discard",
        Some(tip_id),
        Some(tip_id),
        Some(format!("{} file(s)", selected_count)),
    );
    Ok(())
}

/// Discard uncommitted changes and reset the working tree to `tip_id` — no new commit.
/// Errors `Nothing` if the tree is already clean. Delegates to [`discard_working_changes`];
/// returns the (unchanged) tip commit, matching [`rollback_to_commit`]'s return shape.
fn discard_to_tip(repo: &mut Repo, tip_id: &str) -> Result<Commit> {
    discard_working_changes(repo, tip_id, None)?;
    repo.commits
        .iter()
        .rev()
        .find(|c| c.id == tip_id)
        .cloned()
        .ok_or_else(|| KvcError::NoCommit(tip_id.to_string()))
}

/// "Version N" where N is the target's 1-based position among commits reachable from the
/// current branch tip (matches the frontend's per-branch version numbering), falling back
/// to the short id for unreachable commits.
fn version_label(repo: &Repo, commit_id: &str) -> String {
    if let Some(tip) = repo.branches.tip() {
        let reach = ancestors(&repo.commits, tip);
        let pos = repo
            .commits
            .iter()
            .filter(|c| reach.contains(&c.id))
            .position(|c| c.id == commit_id);
        if let Some(pos) = pos {
            return format!("Version {}", pos + 1);
        }
    }
    format!("version {commit_id}")
}

/// Undo the most recent commit, **keeping working-tree files as-is** (soft reset): the undone
/// edits reappear as uncommitted changes on the next scan. Only the index is rewound, for the
/// paths the popped commit touched. Returns the new head commit (or `None` if the log is empty).
///
/// Objects/chain versions from the popped commit are left in place — they're
/// content-addressed, so they're harmless orphans and dedup on any future re-commit.
pub fn undo_last_commit(repo: &mut Repo) -> Result<Option<Commit>> {
    let tip_id = match repo.branches.tip() {
        Some(t) => t.to_string(),
        None => return Ok(None),
    };
    // The tip may sit mid-vec after a branch switch — locate and remove it by id, but only
    // when nothing else depends on it: no child commit anywhere, no other branch tip on it.
    let pos = repo
        .commits
        .iter()
        .position(|c| c.id == tip_id)
        .ok_or_else(|| KvcError::NoCommit(tip_id.clone()))?;
    if repo.commits.iter().any(|c| c.parents.contains(&tip_id)) {
        return Err(KvcError::CannotUndo(
            "later versions build on this one".into(),
        ));
    }
    if repo
        .branches
        .branches
        .iter()
        .any(|(name, tip)| *name != repo.branches.current && *tip == tip_id)
    {
        return Err(KvcError::CannotUndo(
            "another branch points at this version".into(),
        ));
    }
    let last = repo.commits.remove(pos);
    repo.note_commits_truncated(); // the popped commit must leave the log on the next save
    repo.branches
        .set_tip(last.parents.first().map(String::as_str).unwrap_or(""));

    // For each path the undone commit touched, rewind the index to the new tip's tree.
    let tip_tree = current_tree(repo);
    let mut restores: Vec<CommittedFile> = Vec::new();
    let mut removes: Vec<String> = Vec::new();
    for f in &last.files {
        match tip_tree.get(&f.path) {
            Some(pf) if pf.content.is_some() => restores.push(pf.clone()),
            _ => removes.push(f.path.clone()),
        }
    }

    for path in removes {
        repo.index.files.remove(&path);
    }
    for pf in restores {
        // The hash the index needs is blake3 of the file as it sat on disk at the new tip:
        // recorded in `file_hash` since that field existed; only older records pay the full
        // reconstruct-to-hash fallback.
        let hash = match &pf.file_hash {
            Some(h) => h.clone(),
            None => hash_bytes(&bytes_of(repo, &pf)?),
        };
        // size/mtime left 0: the working-tree file is untouched by a soft undo, so its real mtime
        // is unknown here — 0 never matches, forcing the next scan to re-hash (correct, conservative).
        repo.index.files.insert(
            pf.path.clone(),
            TrackedFile {
                hash,
                is_kra: pf.is_kra,
                size: 0,
                mtime: 0,
                partial: false,
            },
        );
    }
    repo.save()?;
    let new_tip = repo
        .branches
        .tip()
        .and_then(|t| repo.commits.iter().find(|c| c.id == t))
        .cloned();
    let _ = crate::ops_log::append(
        repo,
        "undo",
        Some(&tip_id),
        new_tip.as_ref().map(|c| c.id.as_str()),
        Some(format!("undid \"{}\"", last.message)),
    );
    Ok(new_tip)
}

pub(crate) fn commit_id(
    timestamp: &str,
    message: &str,
    parents: &[String],
    files: &[CommittedFile],
) -> String {
    record_id(
        &format!("{timestamp}\n{message}\n{}\n", parents.join(",")),
        files,
    )
}

/// A 12-hex id for a record: `head` (what tells it apart — a commit's time, message and parents)
/// followed by every file's path and content hash. Commits and stashes both use it.
pub(crate) fn record_id(head: &str, files: &[CommittedFile]) -> String {
    let mut seed = head.to_string();
    for f in files {
        seed.push_str(&format!(
            "{}:{}\n",
            f.path,
            f.content.as_deref().unwrap_or("-")
        ));
    }
    hash_bytes(seed.as_bytes())[..12].to_string()
}
