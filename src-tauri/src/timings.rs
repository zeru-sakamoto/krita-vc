//! Operation timings for the Performance report, kept in the artwork's own store
//! (`<store>/timings.json`) so they move with its history — through a folder move, a rename of the
//! store root's parent, and a backup and restore. They used to live in the app's `localStorage`,
//! keyed by the artwork's path, so any of those left them behind.
//!
//! Best-effort telemetry, never history: nothing else reads the file, a missing or unreadable one
//! reads as empty, and writes skip the `ensure_writable` damaged-history gate a timing has no
//! business tripping. A version's own save time is in its record instead
//! ([`crate::repo::Commit::duration_ms`]); this file holds the rest — compares, switches, merges,
//! and the app's round-trip time for its saves.

use crate::error::{KvcError, Result};
use crate::repo::{store_dir_for, write_file_atomic};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

pub const TIMINGS_FILE: &str = "timings.json";

/// Samples kept per kind. Compares get their own allowance because the Version Map fires one per
/// version it draws: sharing one cap let a browse through a long history push every save time out.
pub const CAP_PER_KIND: usize = 100;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct TimingSample {
    pub op: String,
    /// Round-trip duration in milliseconds.
    pub ms: f64,
    /// Unix epoch ms when it completed.
    pub ts: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit_id: Option<String>,
}

// Two app commands can land at once (a save and a compare); without this one would read the file,
// the other write it, and the first write back without the second's sample. Process-wide only:
// the `kvc` CLI never writes timings.
static WRITE: Mutex<()> = Mutex::new(());

fn file_for(kra_path: &Path) -> PathBuf {
    store_dir_for(kra_path).join(TIMINGS_FILE)
}

/// Every sample for this artwork, oldest first. Empty when there are none, the artwork isn't
/// tracked, or the file is unreadable.
pub fn read(kra_path: &Path) -> Vec<TimingSample> {
    read_file(&file_for(kra_path))
}

fn read_file(path: &Path) -> Vec<TimingSample> {
    std::fs::read(path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

/// Append `samples`, then keep the newest [`CAP_PER_KIND`] compares and the newest
/// [`CAP_PER_KIND`] of everything else. Does nothing for an artwork with no store, so a timing
/// can never create one.
pub fn record(kra_path: &Path, samples: &[TimingSample]) -> Result<()> {
    let store = store_dir_for(kra_path);
    if samples.is_empty() || !store.is_dir() {
        return Ok(());
    }
    let path = store.join(TIMINGS_FILE);
    let _guard = WRITE.lock().unwrap_or_else(|e| e.into_inner());
    let mut all = read_file(&path);
    all.extend_from_slice(samples);
    // Sorted so a batch carried over from the old `localStorage` home interleaves with what's
    // already here instead of reading as the newest work. Stable: equal stamps keep their order.
    all.sort_by(|a, b| a.ts.total_cmp(&b.ts));
    let all = cap(all);
    let bytes = serde_json::to_vec(&all).map_err(|e| KvcError::BadIndex(e.to_string()))?;
    write_file_atomic(&path, &bytes)
}

fn cap(all: Vec<TimingSample>) -> Vec<TimingSample> {
    let diffs = all.iter().filter(|s| s.op == "diff").count();
    let others = all.len() - diffs;
    let (mut skip_diffs, mut skip_others) = (
        diffs.saturating_sub(CAP_PER_KIND),
        others.saturating_sub(CAP_PER_KIND),
    );
    all.into_iter()
        .filter(|s| {
            let skip = if s.op == "diff" {
                &mut skip_diffs
            } else {
                &mut skip_others
            };
            if *skip > 0 {
                *skip -= 1;
                false
            } else {
                true
            }
        })
        .collect()
}
