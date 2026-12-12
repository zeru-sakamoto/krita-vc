//! Local branch operations: create, switch, merge, delete. Branches are just named tips
//! over the shared commit DAG (`.kvc/branches.json`); delta chains are keyed by file path,
//! so content is deduplicated across branches automatically.

use crate::commit::{ancestors, current_tree, materialize_tree, tree_at_commit};
use crate::error::{KvcError, Result};
use crate::repo::{Commit, CommittedFile, Repo};
use crate::scan;
use std::collections::{BTreeMap, BTreeSet};

/// Create `name` and switch to it. With no `base` (or base == current branch) the new branch
/// starts at the current tip and the tree is identical, so this is O(1) — no file I/O beyond
/// saving `.kvc/` state. Basing on another branch materializes that branch's tree first (same
/// rules as [`switch_branch`]: refuses on a dirty tree, rewrites only differing files).
pub fn create_branch(repo: &mut Repo, name: &str, base: Option<&str>) -> Result<()> {
    let name = validate_name(name)?;
    if repo.branches.branches.contains_key(&name) {
        return Err(KvcError::BranchExists(name));
    }
    match base.filter(|b| *b != repo.branches.current) {
        None => {
            let tip = repo.branches.tip().unwrap_or("").to_string();
            repo.branches.branches.insert(name.clone(), tip);
            repo.branches.current = name;
            repo.save_branches()
        }
        Some(b) => {
            let tip = repo
                .branches
                .tip_of(b)
                .map(str::to_string)
                .ok_or_else(|| KvcError::NoBranch(b.to_string()))?;
            ensure_clean(repo)?;
            let current = current_tree(repo);
            let target = tree_at_commit(&repo.commits, &tip).unwrap_or_default();
            materialize_tree(repo, &current, &target)?;
            repo.branches.branches.insert(name.clone(), tip);
            repo.branches.current = name;
            repo.save()
        }
    }
}

/// Create `name` starting at an arbitrary *commit* and switch to it — "go back to version 5 and
/// try a different direction". Same rules as [`switch_branch`]: refuses on a dirty tree, rewrites
/// only the files that differ. `commit_id` needn't be any branch's tip; the commits between it
/// and the old tip stay reachable from the branch they were made on.
pub fn create_branch_at(repo: &mut Repo, name: &str, commit_id: &str) -> Result<()> {
    let name = validate_name(name)?;
    if repo.branches.branches.contains_key(&name) {
        return Err(KvcError::BranchExists(name));
    }
    let target = tree_at_commit(&repo.commits, commit_id)
        .ok_or_else(|| KvcError::NoCommit(commit_id.to_string()))?;
    ensure_clean(repo)?;
    let current = current_tree(repo);
    materialize_tree(repo, &current, &target)?;
    repo.branches
        .branches
        .insert(name.clone(), commit_id.to_string());
    repo.branches.current = name;
    repo.save()
}

/// Switch the working tree to `name`. Refuses on a dirty tree (a clean scan also proves
/// there are no untracked files, so materialization cannot clobber unsaved work). Only
/// files whose committed content differs between the two branch trees are rewritten.
pub fn switch_branch(repo: &mut Repo, name: &str) -> Result<()> {
    if !repo.branches.branches.contains_key(name) {
        return Err(KvcError::NoBranch(name.to_string()));
    }
    if name == repo.branches.current {
        return Ok(());
    }
    ensure_clean(repo)?;

    let current = current_tree(repo);
    let target = repo
        .branches
        .tip_of(name)
        .and_then(|t| tree_at_commit(&repo.commits, t))
        .unwrap_or_default();
    materialize_tree(repo, &current, &target)?;
    repo.branches.current = name.to_string();
    repo.save()
}

/// Merge `source` into the current branch. Fast-forwards when possible; otherwise builds a
/// two-parent merge commit via a per-file three-way against the merge base. A `.kra` edited on
/// both sides is merged **layer by layer** ([`crate::merge::merge_three_way`]): each branch's
/// added and edited layers survive, and a layer edited on both keeps both copies (flagged
/// `"C"`). Only when that can't be done (e.g. different color spaces) does the whole-file rule
/// apply: the **source** version wins. When one side deleted the file and the other edited it,
/// the edit is kept (never destroy data on a conflict). Conflicts are flagged `"C"` for the UI.
///
/// The merge commit's `files` records the merged result's diff vs the **first parent**
/// (the current branch) — the invariant `tree_at_commit` folds by.
pub fn merge_branch(repo: &mut Repo, source: &str, author: &str) -> Result<Commit> {
    if source == repo.branches.current {
        return Err(KvcError::NothingToMerge(
            "a branch cannot be merged into itself".into(),
        ));
    }
    let source_tip = repo
        .branches
        .tip_of(source)
        .ok_or_else(|| KvcError::NoBranch(source.to_string()))?
        .to_string();
    ensure_clean(repo)?;

    let current_tip = repo.branches.tip().map(str::to_string);
    let current_ancestors = current_tip
        .as_deref()
        .map(|t| ancestors(&repo.commits, t))
        .unwrap_or_default();
    if current_ancestors.contains(&source_tip) {
        return Err(KvcError::NothingToMerge(format!(
            "{source} is already part of {}",
            repo.branches.current
        )));
    }

    let cur_tree = current_tree(repo);
    let src_tree = tree_at_commit(&repo.commits, &source_tip).unwrap_or_default();

    // Fast-forward: the current branch hasn't moved since `source` split off.
    let ff = match &current_tip {
        None => true,
        Some(tip) => ancestors(&repo.commits, &source_tip).contains(tip),
    };
    if ff {
        materialize_tree(repo, &cur_tree, &src_tree)?;
        repo.branches.set_tip(&source_tip);
        repo.save()?;
        let tip = repo
            .commits
            .iter()
            .find(|c| c.id == source_tip)
            .cloned()
            .expect("source tip commit exists");
        return Ok(tip);
    }

    // Three-way: base = first common ancestor found walking source's history newest-first.
    // With criss-cross merges (multiple LCAs) the worst case is an extra "C" flag — never
    // data loss, since the source content is always kept.
    let src_ancestors = ancestors(&repo.commits, &source_tip);
    let base_tree = repo
        .commits
        .iter()
        .rev()
        .find(|c| src_ancestors.contains(&c.id) && current_ancestors.contains(&c.id))
        .and_then(|c| tree_at_commit(&repo.commits, &c.id))
        .unwrap_or_default();

    let content =
        |t: &BTreeMap<String, CommittedFile>, p: &str| t.get(p).map(|f| f.content.clone());
    let mut paths: BTreeSet<String> = BTreeSet::new();
    paths.extend(base_tree.keys().cloned());
    paths.extend(cur_tree.keys().cloned());
    paths.extend(src_tree.keys().cloned());

    let mut files: Vec<CommittedFile> = Vec::new();
    for p in &paths {
        let (base, cur, src) = (
            content(&base_tree, p),
            content(&cur_tree, p),
            content(&src_tree, p),
        );
        if src == cur || src == base {
            continue; // identical, or only the current branch changed it — first parent already has it
        }
        // From here the source side changed the file vs base.
        let conflicted = cur != base; // ...and so did the current branch: collision
        if conflicted {
            // Both sides edited the same `.kra`: merge it layer by layer rather than letting one
            // side's whole file replace the other's (which silently dropped every layer the
            // current branch added or painted). Falls back to the whole-file rule below when the
            // documents can't be merged that way.
            if let Some(merged) = merge_kra(repo, p, &base_tree, &cur_tree, &src_tree, source) {
                files.push(merged);
                continue;
            }
        }
        match (&src_tree.get(p.as_str()), &cur_tree.get(p.as_str())) {
            (Some(sf), cur_entry) => files.push(CommittedFile {
                path: p.clone(),
                status: if conflicted {
                    "C".into()
                } else if cur_entry.is_some() {
                    "M".into()
                } else {
                    "A".into()
                },
                content: sf.content.clone(),
                is_kra: sf.is_kra,
                file_hash: sf.file_hash.clone(),
                original_size: sf.original_size,
            }),
            (None, Some(cf)) => {
                if conflicted {
                    // Source deleted, current modified: keep the current content (a no-op
                    // entry vs the first-parent tree, so the fold invariant holds) but flag it.
                    files.push(CommittedFile {
                        path: p.clone(),
                        status: "C".into(),
                        content: cf.content.clone(),
                        is_kra: cf.is_kra,
                        file_hash: cf.file_hash.clone(),
                        original_size: cf.original_size,
                    });
                } else {
                    files.push(CommittedFile {
                        path: p.clone(),
                        status: "D".into(),
                        content: None,
                        is_kra: cf.is_kra,
                        file_hash: None,
                        original_size: 0,
                    });
                }
            }
            (None, None) => {} // deleted on both sides
        }
    }

    let timestamp = crate::repo::now_iso();
    let mut parents = Vec::new();
    if let Some(tip) = current_tip {
        parents.push(tip);
    }
    parents.push(source_tip);
    let message = format!("Merge {source} into {}", repo.branches.current);
    let id = crate::commit::commit_id(&timestamp, &message, &parents, &files);
    let commit = Commit {
        id: id.clone(),
        hash: id.clone(),
        message,
        author: author.to_string(),
        timestamp,
        parents,
        branch: repo.branches.current.clone(),
        files,
        restored_from: None,
        // Everything a merge records is already stored.
        stored_bytes: Some(0),
        duration_ms: None,
    };

    // Materialize the merged result: apply the commit's own diff onto the current tree.
    let mut target = cur_tree.clone();
    for f in &commit.files {
        if f.status == "D" {
            target.remove(&f.path);
        } else {
            target.insert(f.path.clone(), f.clone());
        }
    }
    materialize_tree(repo, &cur_tree, &target)?;

    // Materialize rewrote the changed files (re-zipped bytes for a .kra) and recorded their
    // fresh on-disk hashes in the index — carry those into the commit record so a later
    // `undo` of this merge rewinds the index to hashes that match reality.
    let mut commit = commit;
    for f in &mut commit.files {
        if f.content.is_some() {
            if let Some(tf) = repo.index.files.get(&f.path) {
                f.file_hash = Some(tf.hash.clone());
            }
        }
    }

    repo.commits.push(commit.clone());
    repo.branches.set_tip(&id);
    repo.save()?;
    Ok(commit)
}

/// Layer-level three-way merge of one `.kra` edited on both branches (see
/// [`crate::merge::merge_three_way`]), stored and described as the merge commit's entry. `None`
/// when it doesn't apply (not a `.kra` on all three sides) or can't be done (e.g. different color
/// spaces) — the caller then falls back to the whole-file rule, which never fails.
fn merge_kra(
    repo: &mut Repo,
    path: &str,
    base_tree: &BTreeMap<String, CommittedFile>,
    cur_tree: &BTreeMap<String, CommittedFile>,
    src_tree: &BTreeMap<String, CommittedFile>,
    source: &str,
) -> Option<CommittedFile> {
    let (bf, cf, sf) = (
        base_tree.get(path)?,
        cur_tree.get(path)?,
        src_tree.get(path)?,
    );
    if !(bf.is_kra && cf.is_kra && sf.is_kra) {
        return None;
    }
    let attempt = |repo: &mut Repo| -> Result<CommittedFile> {
        let base = crate::commit::bytes_of(repo, bf)?;
        let ours = crate::commit::bytes_of(repo, cf)?;
        let theirs = crate::commit::bytes_of(repo, sf)?;
        let merged = crate::merge::merge_three_way(&base, &ours, &theirs, source)?;
        drop((base, ours, theirs));
        let prev = cf
            .content
            .as_deref()
            .and_then(|h| crate::kra::load_manifest(repo, path, h).ok());
        let content = crate::kra::commit_kra(repo, path, &merged.bytes, prev.as_deref())?;
        Ok(CommittedFile {
            path: path.to_string(),
            status: if merged.conflicted { "C" } else { "M" }.into(),
            content: Some(content),
            is_kra: true,
            // Filled in from the index once the merged file is written.
            file_hash: None,
            original_size: merged.bytes.len() as u64,
        })
    };
    attempt(repo).ok()
}

/// Remove the branch label. Its commits stay in history (harmless unreachable data,
/// content-addressed objects tolerate orphans; no vacuum).
pub fn delete_branch(repo: &mut Repo, name: &str) -> Result<()> {
    if name == "main" {
        return Err(KvcError::DeleteMain);
    }
    if name == repo.branches.current {
        return Err(KvcError::DeleteCurrent);
    }
    let Some(old_tip) = repo.branches.branches.remove(name) else {
        return Err(KvcError::NoBranch(name.to_string()));
    };
    repo.save_branches()?;
    let old_tip = if old_tip.is_empty() {
        None
    } else {
        Some(old_tip.as_str())
    };
    let _ = crate::ops_log::append(
        repo,
        "branch_delete",
        old_tip,
        None,
        Some(format!("deleted \"{name}\"")),
    );
    Ok(())
}

fn ensure_clean(repo: &Repo) -> Result<()> {
    if scan::scan(repo)?.is_empty() {
        Ok(())
    } else {
        Err(KvcError::DirtyTree)
    }
}

fn validate_name(name: &str) -> Result<String> {
    let name = name.trim();
    if name.is_empty() || name.len() > 60 {
        return Err(KvcError::BadBranchName("use 1-60 characters".into()));
    }
    if name.chars().any(|c| {
        c.is_control() || matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|')
    }) {
        return Err(KvcError::BadBranchName(
            "avoid slashes, quotes, and punctuation like : * ? < > |".into(),
        ));
    }
    Ok(name.to_string())
}
