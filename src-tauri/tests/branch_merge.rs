//! Branch merges of a `.kra` edited on both branches: merged layer by layer, never by letting one
//! side's whole file replace the other's (which dropped every layer the current branch had added).

use krita_vc_lib::{branch, commit, kra, merge, repo, scan};

mod common;
use common::{pack_kra, tiled};

/// One top-level paint layer: (name, uuid, filename, tile payload).
type L<'a> = (&'a str, &'a str, &'a str, &'a str);

/// A `.kra` whose stack is `layers`, top-first like Krita writes it.
fn doc(layers: &[L]) -> Vec<u8> {
    let body: String = layers
        .iter()
        .map(|(name, uuid, file, _)| {
            format!(
                r#"<layer name="{name}" uuid="{uuid}" opacity="255" compositeop="normal" nodetype="paintlayer" filename="{file}" visible="1"/>
"#
            )
        })
        .collect();
    let md = format!(
        r#"<!DOCTYPE DOC>
<DOC><IMAGE name="img" colorspacename="RGBA" width="128" height="128"><layers>
{body}</layers></IMAGE></DOC>"#
    );
    let mut entries = vec![
        ("mimetype".to_string(), b"application/x-krita".to_vec()),
        ("maindoc.xml".to_string(), md.into_bytes()),
        ("mergedimage.png".to_string(), b"stale composite".to_vec()),
    ];
    for (_, _, file, px) in layers {
        entries.push((
            format!("img/layers/{file}"),
            tiled(&[(0, 0, px.as_bytes())]),
        ));
    }
    let refs: Vec<(&str, Vec<u8>)> = entries
        .iter()
        .map(|(n, b)| (n.as_str(), b.clone()))
        .collect();
    pack_kra(&refs)
}

/// (name, uuid, tile payload) of every top-level layer of `kra`, top-first.
fn stack(kra_bytes: &[u8]) -> Vec<(String, String, Vec<u8>)> {
    let md = kra::read_entry(kra_bytes, "maindoc.xml").unwrap();
    let xml = String::from_utf8(md).unwrap();
    let opts = roxmltree::ParsingOptions {
        allow_dtd: true,
        ..Default::default()
    };
    let d = roxmltree::Document::parse_with_options(&xml, opts).unwrap();
    let layers = d.descendants().find(|n| n.has_tag_name("layers")).unwrap();
    layers
        .children()
        .filter(|n| n.has_tag_name("layer"))
        .map(|l| {
            let file = l.attribute("filename").unwrap();
            let data = kra::read_entry(kra_bytes, &format!("img/layers/{file}")).unwrap();
            (
                l.attribute("name").unwrap().to_string(),
                l.attribute("uuid").unwrap().to_string(),
                data,
            )
        })
        .collect()
}

fn px(s: &str) -> Vec<u8> {
    tiled(&[(0, 0, s.as_bytes())])
}

const BG: L = ("Background", "bg", "layer1", "white");
const PAINT: L = ("Paint Layer 1", "p1", "layer2", "green");

/// The reported bug: main adds a border layer, the branch paints over the existing layer. The
/// merge must keep both — it used to keep only the branch's whole file, losing the border.
#[test]
fn layers_added_on_main_survive_a_merge_of_edits_from_a_branch() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("art.kra");
    std::fs::write(&path, doc(&[PAINT, BG])).unwrap();
    repo::Repo::init(&path).unwrap();
    let mut r = repo::Repo::open(&path).unwrap();
    commit::commit_snapshot(&mut r, "added paint", "t").unwrap();

    branch::create_branch(&mut r, "test-branch", None).unwrap();
    let blue = ("Paint Layer 1", "p1", "layer2", "green+blue");
    std::fs::write(&path, doc(&[blue, BG])).unwrap();
    commit::commit_snapshot(&mut r, "new color", "t").unwrap();

    branch::switch_branch(&mut r, "main").unwrap();
    let border = ("Paint Layer 2", "p2", "layer3", "red border");
    std::fs::write(&path, doc(&[border, PAINT, BG])).unwrap();
    commit::commit_snapshot(&mut r, "bordered", "t").unwrap();

    let m = branch::merge_branch(&mut r, "test-branch", "t").unwrap();
    assert_eq!(
        m.files[0].status, "M",
        "a clean layer merge isn't a conflict"
    );

    let merged = std::fs::read(&path).unwrap();
    let got = stack(&merged);
    assert_eq!(
        got,
        vec![
            ("Paint Layer 2".into(), "p2".into(), px("red border")),
            ("Paint Layer 1".into(), "p1".into(), px("green+blue")),
            ("Background".into(), "bg".into(), px("white")),
        ]
    );
    // The stale composite would show main without the branch's paint.
    assert!(kra::read_entry(&merged, "mergedimage.png").is_err());
    assert!(scan::scan(&r).unwrap().is_empty());

    // The stored version is what landed on disk.
    let tip = r.branches.tip().unwrap().to_string();
    assert_eq!(
        stack(&commit::file_at_commit(&r, "art.kra", &tip).unwrap()),
        got
    );
}

#[test]
fn layers_added_on_both_sides_are_all_kept_in_place() {
    let base = doc(&[PAINT, BG]);
    let ours = doc(&[("Ours", "o", "layer3", "o"), PAINT, BG]);
    // Krita renumbered theirs' files; the added layer sits between the other two.
    let theirs = doc(&[
        ("Paint Layer 1", "p1", "layer3", "green"),
        ("Theirs", "t", "layer2", "t"),
        ("Background", "bg", "layer1", "white"),
    ]);
    let m = merge::merge_three_way(&base, &ours, &theirs, "feat").unwrap();
    assert!(!m.conflicted);
    let names: Vec<_> = stack(&m.bytes)
        .into_iter()
        .map(|(n, _, d)| (n, d))
        .collect();
    assert_eq!(
        names,
        vec![
            ("Ours".into(), px("o")),
            ("Paint Layer 1".into(), px("green")),
            ("Theirs".into(), px("t")),
            ("Background".into(), px("white")),
        ]
    );
}

#[test]
fn a_layer_edited_on_both_sides_keeps_both_versions_and_flags_it() {
    let base = doc(&[PAINT, BG]);
    let ours = doc(&[("Paint Layer 1", "p1", "layer2", "ours"), BG]);
    let theirs = doc(&[("Paint Layer 1", "p1", "layer2", "theirs"), BG]);
    let m = merge::merge_three_way(&base, &ours, &theirs, "feat").unwrap();
    assert!(m.conflicted);
    let got = stack(&m.bytes);
    assert_eq!(got.len(), 3);
    assert_eq!(got[0].0, "Paint Layer 1 (feat)");
    assert_eq!(got[0].2, px("theirs"));
    assert_ne!(got[0].1, "p1", "the copy gets its own identity");
    assert_eq!(
        (got[1].0.as_str(), got[1].1.as_str()),
        ("Paint Layer 1", "p1")
    );
    assert_eq!(got[1].2, px("ours"));
}

#[test]
fn deletions_apply_unless_the_other_side_edited_the_layer() {
    let base = doc(&[PAINT, BG]);
    // Theirs deletes the paint layer that ours left alone: it goes.
    let ours = doc(&[PAINT, ("Background", "bg", "layer1", "grey")]);
    let theirs = doc(&[BG]);
    let m = merge::merge_three_way(&base, &ours, &theirs, "feat").unwrap();
    assert!(!m.conflicted);
    assert_eq!(
        stack(&m.bytes),
        vec![("Background".into(), "bg".into(), px("grey"))]
    );

    // Ours deletes it, theirs edited it: the edit is kept.
    let ours = doc(&[BG]);
    let theirs = doc(&[("Paint Layer 1", "p1", "layer2", "edited"), BG]);
    let m = merge::merge_three_way(&base, &ours, &theirs, "feat").unwrap();
    assert!(m.conflicted);
    assert_eq!(stack(&m.bytes)[0].2, px("edited"));
}

#[test]
fn file_name_collisions_are_renamed_not_clobbered() {
    let base = doc(&[BG]);
    // Both sides add a different layer under the same data file name.
    let ours = doc(&[("Ours", "o", "layer2", "o"), BG]);
    let theirs = doc(&[("Theirs", "t", "layer2", "t"), BG]);
    let m = merge::merge_three_way(&base, &ours, &theirs, "feat").unwrap();
    let got: Vec<_> = stack(&m.bytes)
        .into_iter()
        .map(|(n, _, d)| (n, d))
        .collect();
    assert!(got.contains(&("Ours".into(), px("o"))));
    assert!(got.contains(&("Theirs".into(), px("t"))));
    assert_eq!(got.len(), 3);
}

/// Both branches already hold the same edit to a layer (e.g. it was painted before the branches
/// split in Krita's memory, then saved on each): nothing to carry, and nothing to review.
#[test]
fn the_same_change_on_both_sides_is_not_a_conflict() {
    let base = doc(&[PAINT, BG]);
    let edited = ("Paint Layer 1", "p1", "layer2", "edited");
    // Ours also added a layer, so Krita renumbered the files.
    let ours = doc(&[
        ("New", "n", "layer2", "new"),
        ("Paint Layer 1", "p1", "layer3", "edited"),
        ("Background", "bg", "layer4", "white"),
    ]);
    let theirs = doc(&[edited, BG]);
    let m = merge::merge_three_way(&base, &ours, &theirs, "feat").unwrap();
    assert!(!m.conflicted);
    let names: Vec<_> = stack(&m.bytes)
        .into_iter()
        .map(|(n, _, d)| (n, d))
        .collect();
    assert_eq!(
        names,
        vec![
            ("New".into(), px("new")),
            ("Paint Layer 1".into(), px("edited")),
            ("Background".into(), px("white")),
        ]
    );
}
