//! Export every commit of a tracked painting as its own numbered .kra, for the report's
//! evaluation (Testing Tracker: P1/P2 revision folders). Read-only on the store.
//!
//! KVC_EXPORT_DOC=<tracked .kra> KVC_EXPORT_OUT=<folder> KVC_EXPORT_PREFIX=P2 \
//!   cargo test --release --test export_revisions -- --ignored --nocapture

use krita_vc_lib::{commit, kra, repo};
use std::path::PathBuf;

#[test]
#[ignore]
fn export_revisions() {
    let doc = PathBuf::from(std::env::var("KVC_EXPORT_DOC").expect("set KVC_EXPORT_DOC"));
    let out = PathBuf::from(std::env::var("KVC_EXPORT_OUT").expect("set KVC_EXPORT_OUT"));
    let prefix = std::env::var("KVC_EXPORT_PREFIX").unwrap_or_else(|_| "P".into());
    std::fs::create_dir_all(&out).unwrap();
    let r = repo::Repo::open(&doc).unwrap();
    for (i, c) in r.commits.iter().enumerate() {
        let f = c
            .files
            .iter()
            .find(|f| f.is_kra)
            .expect("commit has no .kra");
        let tree = commit::tree_at_commit(&r.commits, &c.id).unwrap();
        let entry = tree.get(&f.path).unwrap();
        let bytes = kra::reconstruct_kra(&r, &f.path, entry.content.as_deref().unwrap()).unwrap();
        let name = format!("{prefix}_r{:02}.kra", i + 1);
        std::fs::write(out.join(&name), &bytes).unwrap();
        println!("{name}\t{}\t{}\t{}", c.id, c.message, bytes.len());
    }
}
