//! Combining two versions of the same `.kra` by folding their layer stacks together.
//!
//! Used when bringing a set-aside change back (`stash::pop`) onto a `.kra` that's been edited
//! since. Instead of refusing the conflict, we merge the layers the set-aside version actually
//! added or modified into the working file so the artist can reconcile them by hand in Krita.
//! Given the committed `ancestor` both sides diverged from, incoming layers unchanged since then
//! are skipped (compared on pixel/vector data + meaningful metadata, *not* the raw `maindoc.xml`
//! — Krita rewrites volatile attributes like `selected` every save) so unchanged layers aren't
//! duplicated. The rest land on top; a top-level layer whose name already exists is suffixed
//! ` [2]`, ` [3]`, … Every folded layer's data files and its uuid are remapped to fresh,
//! collision-free ids so the merged archive stays internally consistent.
//!
//! Deliberately narrow — it combines *whole* layers, it does not reconcile pixels within a layer
//! (that's the manual part the artist does). It refuses rather than emit a file Krita can't open
//! when the two versions use different color spaces; a canvas-*size* difference is allowed
//! through (Krita opens it — the incoming layers may just sit at an offset).
//!
//! The rewrite works on the raw `maindoc.xml` text: `roxmltree` (read-only) locates the exact
//! byte range of each incoming `<layer>` subtree and the base `<layers>` insertion point, and the
//! id/name swaps are string replaces of whole `attr="value"` tokens. uuids (`{hex}`) and
//! filenames (`layerN`) never contain XML-special characters, so those replaces are unambiguous.

use crate::error::{KvcError, Result};
use std::collections::{HashMap, HashSet};
use std::io::{Cursor, Seek, Write};
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive};

/// Fold `incoming`'s layers into `base` (both raw `.kra` bytes) and return the merged `.kra`.
///
/// `ancestor` is the committed version both `base` and `incoming` diverged from — the merge base.
/// Incoming top-level layers unchanged from it (same uuid, same pixel/vector data, same meaningful
/// metadata) are the ones the set-aside version never touched; they're skipped so only the artist's
/// added/modified layers fold in, instead of duplicating every unchanged layer. The comparison is
/// on layer *content*, never the raw `maindoc.xml` text — Krita rewrites volatile per-save
/// attributes (`selected`, …) every save, so an untouched layer's XML still differs between two
/// saves. `None` (no committed base) folds all.
pub fn merge_layers(base: &[u8], incoming: &[u8], ancestor: Option<&[u8]>) -> Result<Vec<u8>> {
    Ok(merge_layers_into(base, incoming, ancestor, Cursor::new(Vec::new()))?.into_inner())
}

/// [`merge_layers`] written straight into `out`. Bringing set-aside work back hands it the temp file
/// beside the artwork, so the merged document — larger than either input — is never held whole in
/// memory on top of the three it's built from.
pub fn merge_layers_into<W: Write + Seek>(
    base: &[u8],
    incoming: &[u8],
    ancestor: Option<&[u8]>,
    out: W,
) -> Result<W> {
    let base_doc = read_entry(base, "maindoc.xml")?;
    let inc_doc = read_entry(incoming, "maindoc.xml")?;
    let base_xml =
        std::str::from_utf8(&base_doc).map_err(|_| fail("base maindoc.xml is not UTF-8"))?;
    let inc_xml =
        std::str::from_utf8(&inc_doc).map_err(|_| fail("set-aside maindoc.xml is not UTF-8"))?;

    let opts = roxmltree::ParsingOptions {
        allow_dtd: true,
        ..Default::default()
    };
    let base_tree = roxmltree::Document::parse_with_options(base_xml, opts)
        .map_err(|e| fail(&format!("base maindoc: {e}")))?;
    let inc_tree = roxmltree::Document::parse_with_options(inc_xml, opts)
        .map_err(|e| fail(&format!("set-aside maindoc: {e}")))?;

    let base_image = image_node(&base_tree)?;
    let inc_image = image_node(&inc_tree)?;

    // Color space must match or the copied layer data is in the wrong pixel format and Krita
    // won't open it. Canvas size mismatch is allowed through (opens; layers may sit offset).
    let base_cs = base_image.attribute("colorspacename").unwrap_or("");
    let inc_cs = inc_image.attribute("colorspacename").unwrap_or("");
    if base_cs != inc_cs {
        return Err(fail(&format!(
            "different color space ({} vs {}) — bring the set-aside work back onto a clean file",
            or_q(base_cs),
            or_q(inc_cs)
        )));
    }

    let base_name = base_image.attribute("name").unwrap_or("");
    let inc_name = inc_image.attribute("name").unwrap_or("");
    let base_layers = layers_node(base_image)?;
    let inc_layers = layers_node(inc_image)?;

    // What already exists in base, so new ids/names avoid it. Filenames come from the maindoc
    // *and* the actual archive (an orphan `layers/layerN` with no maindoc entry would still
    // collide with a freshly-assigned name).
    let mut taken_names: HashSet<String> = descendant_attr(base_layers, "name");
    let mut taken_files: HashSet<String> = descendant_attr(base_layers, "filename");
    taken_files.extend(archive_layer_files(base, base_name)?);
    let taken_uuids: HashSet<String> = descendant_attr(base_layers, "uuid");

    // Fresh `layerN` filenames above base's highest numeric suffix.
    let mut next_fn = 1 + taken_files
        .iter()
        .filter_map(|f| f.strip_prefix("layer").and_then(|n| n.parse::<u64>().ok()))
        .max()
        .unwrap_or(0);
    let mut used_fn: HashSet<String> = HashSet::new();
    let mut uid_ctr: u64 = 0;

    // Ancestor's top-level layers keyed by uuid, so an unchanged incoming layer can be recognised
    // and skipped rather than folded in as a duplicate.
    let anc_layers = match ancestor {
        Some(anc) => ancestor_top_layers(anc)?,
        None => HashMap::new(),
    };

    let mut fragments: Vec<String> = Vec::new();
    // (old filename, new filename) for every incoming layer data file, so `repackage` can copy
    // the archive entries under their new names.
    let mut file_renames: Vec<(String, String)> = Vec::new();

    // Top-level incoming layers, in document order (Krita writes top-first).
    for layer in inc_layers
        .children()
        .filter(|n| n.is_element() && n.has_tag_name("layer"))
    {
        // Skip a layer the set-aside version left untouched — same tile pixels and same meaningful
        // metadata as the ancestor it diverged from, so folding it in would just duplicate an
        // unchanged layer into the working file. Only added/modified layers cross over. Any
        // difference, or an unmatched uuid, falls through and folds in, so no real change is
        // dropped. Compared on content, not raw XML: Krita's per-save attribute churn (`selected`
        // on the active layer, …) and its unstable tile *ordering* would otherwise make every
        // untouched layer look changed.
        if let Some((anc_sig, anc_content)) =
            layer.attribute("uuid").and_then(|u| anc_layers.get(u))
        {
            let files: HashSet<String> = subtree_attr(layer, "filename").into_iter().collect();
            if *anc_sig == layer_sig(layer)
                && *anc_content == layer_content(incoming, inc_name, &files)?
            {
                continue;
            }
        }

        let mut frag = inc_xml[layer.range()].to_string();

        // Remap every filename in this subtree (self + nested masks/children) to a fresh name.
        for old in subtree_attr(layer, "filename") {
            let new = loop {
                let cand = format!("layer{next_fn}");
                next_fn += 1;
                if !taken_files.contains(&cand) && !used_fn.contains(&cand) {
                    break cand;
                }
            };
            used_fn.insert(new.clone());
            frag = frag.replace(&attr("filename", &old), &attr("filename", &new));
            file_renames.push((old, new));
        }

        // Remap every uuid to a fresh unique one.
        for old in subtree_attr(layer, "uuid") {
            let new = loop {
                let cand = fresh_uuid(&old, uid_ctr);
                uid_ctr += 1;
                if !taken_uuids.contains(&cand) {
                    break cand;
                }
            };
            frag = frag.replace(&attr("uuid", &old), &attr("uuid", &new));
        }

        // Suffix the top-level layer's name on a clash — opening tag only, so nested layer/mask
        // names are left alone (name uniqueness isn't required, only clarity for the artist).
        if let Some(name) = layer.attribute("name") {
            if taken_names.contains(name) {
                let new = unique_name(name, &taken_names);
                let gt = frag.find('>').unwrap_or(frag.len());
                if let Some(open) = set_open_name(&frag[..gt], &xml_escape(&new)) {
                    frag = format!("{open}{}", &frag[gt..]);
                }
                taken_names.insert(new);
            } else {
                taken_names.insert(name.to_string());
            }
        }

        fragments.push(frag);
    }

    if fragments.is_empty() {
        // Either the set-aside file has no layers, or every layer matched the ancestor so its only
        // changes are outside the layer stack (e.g. canvas size) — nothing a layer merge can fold.
        return Err(fail("set-aside file has no changed layers to bring back"));
    }
    // Every ancestor layer's decompressed tiles, needed only to pick what folds in: not carried
    // through the repack.
    drop(anc_layers);

    // Splice the fragments in as the first children of base's <layers> (top of the stack).
    let insert_at = layers_insert_at(base_xml, base_layers, fail)?;
    let mut merged = String::with_capacity(
        base_xml.len() + fragments.iter().map(String::len).sum::<usize>() + fragments.len(),
    );
    merged.push_str(&base_xml[..insert_at]);
    for frag in &fragments {
        merged.push('\n');
        merged.push_str(frag);
    }
    merged.push_str(&base_xml[insert_at..]);

    repackage(
        base,
        incoming,
        &merged,
        base_name,
        inc_name,
        &file_renames,
        out,
    )
}

/// Rebuild the `.kra`: every base entry (with `maindoc.xml` swapped for the merged one), then the
/// incoming layer data files copied under their new names into base's `layers/` directory.
///
/// Every entry but `maindoc.xml` is **raw-copied** — its compressed bytes, crc32 and size carried
/// over as they are — rather than inflated and deflated again at the library default, level 6,
/// which was a full compress pass over the whole painting for bytes that don't change.
fn repackage<W: Write + Seek>(
    base: &[u8],
    incoming: &[u8],
    merged_maindoc: &str,
    base_image: &str,
    inc_image: &str,
    file_renames: &[(String, String)],
    out: W,
) -> Result<W> {
    let mut base_zip = ZipArchive::new(Cursor::new(base)).map_err(zip_err)?;
    let mut inc_zip = ZipArchive::new(Cursor::new(incoming)).map_err(zip_err)?;
    let rename: HashMap<&str, &str> = file_renames
        .iter()
        .map(|(o, n)| (o.as_str(), n.as_str()))
        .collect();

    let mut zw = zip::ZipWriter::new(out);
    {
        // Base entries in original order; mimetype stays first + stored, like Krita writes it.
        for i in 0..base_zip.len() {
            let f = base_zip.by_index_raw(i).map_err(zip_err)?;
            if f.is_dir() {
                continue;
            }
            if f.name() == "maindoc.xml" {
                drop(f);
                zw.start_file("maindoc.xml", opts("maindoc.xml"))
                    .map_err(zip_err)?;
                zw.write_all(merged_maindoc.as_bytes())?;
            } else {
                zw.raw_copy_file(f).map_err(zip_err)?;
            }
        }

        // Incoming layer files -> base's layers/ dir under fresh names. `layer2.defaultpixel` and
        // `layer2.shapelayer/content.svg` ride along on their filename component.
        let inc_prefix = format!("{inc_image}/layers/");
        let base_prefix = format!("{base_image}/layers/");
        for i in 0..inc_zip.len() {
            let Some(new_name) = inc_zip.name_for_index(i).and_then(|name| {
                let rest = name.strip_prefix(&inc_prefix)?;
                let split = rest.find(['.', '/']).unwrap_or(rest.len());
                let new_fn = rename.get(&rest[..split])?;
                Some(format!("{base_prefix}{new_fn}{}", &rest[split..]))
            }) else {
                continue;
            };
            let f = inc_zip.by_index_raw(i).map_err(zip_err)?;
            if f.is_dir() {
                continue;
            }
            zw.raw_copy_file_rename(f, new_name).map_err(zip_err)?;
        }
    }
    zw.finish().map_err(zip_err)
}

// --- small helpers ---------------------------------------------------------------------

fn fail(msg: &str) -> KvcError {
    KvcError::MergeFailed(msg.to_string())
}

fn or_q(s: &str) -> &str {
    if s.is_empty() {
        "?"
    } else {
        s
    }
}

pub(crate) fn zip_err(e: zip::result::ZipError) -> KvcError {
    KvcError::CorruptZip(e.to_string())
}

/// mimetype stored first, everything else deflated — the shape Krita reads.
pub(crate) fn opts(name: &str) -> SimpleFileOptions {
    let method = if name == "mimetype" {
        CompressionMethod::Stored
    } else {
        CompressionMethod::Deflated
    };
    SimpleFileOptions::default().compression_method(method)
}

pub(crate) fn attr(key: &str, value: &str) -> String {
    format!("{key}=\"{value}\"")
}

/// The byte offset just past a `<layers …>` opening tag, i.e. where its first child begins.
/// The first `'>'` after `<layers` closes it — Krita never puts `'>'` inside an attribute value.
pub(crate) fn layers_insert_at(
    xml: &str,
    layers: roxmltree::Node,
    fail: impl Fn(&str) -> KvcError,
) -> Result<usize> {
    let lr = layers.range();
    Ok(lr.start
        + xml[lr.clone()]
            .find('>')
            .ok_or_else(|| fail("<layers> tag is malformed"))?
        + 1)
}

/// Read one archive entry's bytes. `missing` builds the error, so [`crate::stage`] can reuse this
/// without reporting a staging problem as a set-aside merge failure.
pub(crate) fn read_entry_with(
    zip_bytes: &[u8],
    name: &str,
    missing: impl Fn(&str) -> KvcError,
) -> Result<Vec<u8>> {
    let mut zip = ZipArchive::new(Cursor::new(zip_bytes)).map_err(zip_err)?;
    let mut f = zip
        .by_name(name)
        .map_err(|_| missing(&format!("missing {name}")))?;
    let buf = crate::repo::read_entry_capped(&mut f)?;
    Ok(buf)
}

fn read_entry(zip_bytes: &[u8], name: &str) -> Result<Vec<u8>> {
    read_entry_with(zip_bytes, name, fail)
}

/// The first `<IMAGE>` element. `fail` builds the error — see [`read_entry_with`].
pub(crate) fn image_node_with<'a>(
    doc: &'a roxmltree::Document<'a>,
    fail: impl Fn(&str) -> KvcError,
) -> Result<roxmltree::Node<'a, 'a>> {
    doc.descendants()
        .find(|n| n.has_tag_name("IMAGE"))
        .ok_or_else(|| fail("maindoc.xml has no <IMAGE>"))
}

fn image_node<'a>(doc: &'a roxmltree::Document<'a>) -> Result<roxmltree::Node<'a, 'a>> {
    image_node_with(doc, fail)
}

/// The `<layers>` element that is a direct child of `<IMAGE>` — the document's top-level stack.
/// This is the grain both the set-aside merge and layer-subset staging speak: a group layer is
/// one of these children, so it is always taken or left whole and the XML can never reference a
/// data file that wasn't copied.
pub(crate) fn layers_node_with<'a>(
    image: roxmltree::Node<'a, 'a>,
    fail: impl Fn(&str) -> KvcError,
) -> Result<roxmltree::Node<'a, 'a>> {
    image
        .children()
        .find(|n| n.is_element() && n.has_tag_name("layers"))
        .ok_or_else(|| fail("maindoc.xml has no <layers>"))
}

fn layers_node<'a>(image: roxmltree::Node<'a, 'a>) -> Result<roxmltree::Node<'a, 'a>> {
    layers_node_with(image, fail)
}

/// Every value of `attr` across `node` and its descendants (`descendants()` includes `node`).
pub(crate) fn descendant_attr(node: roxmltree::Node, attr: &str) -> HashSet<String> {
    node.descendants()
        .filter_map(|n| n.attribute(attr).map(str::to_string))
        .collect()
}

/// Like [`descendant_attr`] but a de-duplicated list in document order (stable id remapping).
pub(crate) fn subtree_attr(node: roxmltree::Node, attr: &str) -> Vec<String> {
    let mut seen = HashSet::new();
    node.descendants()
        .filter_map(|n| n.attribute(attr).map(str::to_string))
        .filter(|v| seen.insert(v.clone()))
        .collect()
}

/// Filename components of every `<image>/layers/<name>...` entry in a `.kra` archive — read from
/// the central directory, not by opening each entry.
pub(crate) fn archive_layer_files(kra: &[u8], image: &str) -> Result<HashSet<String>> {
    let prefix = format!("{image}/layers/");
    let zip = ZipArchive::new(Cursor::new(kra)).map_err(zip_err)?;
    let mut out = HashSet::new();
    for name in zip.file_names() {
        if let Some(rest) = name.strip_prefix(&prefix) {
            let split = rest.find(['.', '/']).unwrap_or(rest.len());
            if split > 0 {
                out.insert(rest[..split].to_string());
            }
        }
    }
    Ok(out)
}

/// The data-file names (`layerN`, as [`archive_layer_files`] reads them) of `ancestor`'s top-level
/// layers that `incoming` also has, matched by uuid — the only ancestor layers [`merge_layers`]
/// ever compares — and the `<image>/layers/` prefix they sit under. Lets the caller rebuild the
/// ancestor from those alone.
pub(crate) fn shared_layer_files(
    ancestor: &[u8],
    incoming: &[u8],
) -> Result<(String, HashSet<String>)> {
    let anc_doc = read_entry(ancestor, "maindoc.xml")?;
    let inc_doc = read_entry(incoming, "maindoc.xml")?;
    let anc_xml =
        std::str::from_utf8(&anc_doc).map_err(|_| fail("ancestor maindoc.xml is not UTF-8"))?;
    let inc_xml =
        std::str::from_utf8(&inc_doc).map_err(|_| fail("set-aside maindoc.xml is not UTF-8"))?;
    let opts = roxmltree::ParsingOptions {
        allow_dtd: true,
        ..Default::default()
    };
    let anc_tree = roxmltree::Document::parse_with_options(anc_xml, opts)
        .map_err(|e| fail(&format!("ancestor maindoc: {e}")))?;
    let inc_tree = roxmltree::Document::parse_with_options(inc_xml, opts)
        .map_err(|e| fail(&format!("set-aside maindoc: {e}")))?;
    fn top<'a>(image: roxmltree::Node<'a, 'a>) -> Result<Vec<roxmltree::Node<'a, 'a>>> {
        Ok(layers_node(image)?
            .children()
            .filter(|n| n.is_element() && n.has_tag_name("layer"))
            .collect())
    }
    let anc_image = image_node(&anc_tree)?;
    let incoming_uuids: HashSet<&str> = top(image_node(&inc_tree)?)?
        .iter()
        .filter_map(|l| l.attribute("uuid"))
        .collect();
    let mut files = HashSet::new();
    for layer in top(anc_image)? {
        if layer
            .attribute("uuid")
            .is_some_and(|u| incoming_uuids.contains(u))
        {
            files.extend(subtree_attr(layer, "filename"));
        }
    }
    let prefix = format!("{}/layers/", anc_image.attribute("name").unwrap_or(""));
    Ok((prefix, files))
}

/// Layer attributes that mark a real creative choice — not Krita's per-save UI churn (`selected`
/// on the active layer, `collapsed`, timeline flags, …). A change to one means the layer was
/// modified. Kept deliberately small: an attribute left off here is simply ignored, which at worst
/// skips folding an obscure metadata tweak — never a spurious duplicate, the bug this fixes.
const LAYER_ATTRS: &[&str] = &["name", "opacity", "compositeop", "visible", "x", "y"];

/// Order-independent signature of a layer's meaningful metadata (parsed attributes, not raw text),
/// ignoring the volatile attributes Krita rewrites every save.
fn layer_sig(layer: roxmltree::Node) -> String {
    LAYER_ATTRS
        .iter()
        .map(|k| format!("{k}={}", layer.attribute(*k).unwrap_or("")))
        .collect::<Vec<_>>()
        .join("\u{0}")
}

/// Ancestor's top-level layers keyed by uuid → (metadata signature, canonical tile content). An
/// incoming layer whose uuid, signature *and* content all match one of these is unchanged since the
/// set-aside version diverged, so it's skipped rather than folded in as a duplicate.
fn ancestor_top_layers(anc: &[u8]) -> Result<HashMap<String, (String, Vec<Vec<u8>>)>> {
    let doc = read_entry(anc, "maindoc.xml")?;
    let xml = std::str::from_utf8(&doc).map_err(|_| fail("ancestor maindoc.xml is not UTF-8"))?;
    let opts = roxmltree::ParsingOptions {
        allow_dtd: true,
        ..Default::default()
    };
    let tree = roxmltree::Document::parse_with_options(xml, opts)
        .map_err(|e| fail(&format!("ancestor maindoc: {e}")))?;
    let image = image_node(&tree)?;
    let name = image.attribute("name").unwrap_or("");
    let layers = layers_node(image)?;
    let mut out = HashMap::new();
    for layer in layers
        .children()
        .filter(|n| n.is_element() && n.has_tag_name("layer"))
    {
        if let Some(uuid) = layer.attribute("uuid") {
            let files: HashSet<String> = subtree_attr(layer, "filename").into_iter().collect();
            out.insert(
                uuid.to_string(),
                (layer_sig(layer), layer_content(anc, name, &files)?),
            );
        }
    }
    Ok(out)
}

/// A layer's canonical content: every `<image>/layers/<file>...` archive entry for `files`, each
/// normalized (see [`canon_entry`]), collected into a sorted, filename-independent multiset.
/// Sorting (not keying by name) is deliberate — Krita can renumber the `layerN` files between saves
/// even when the pixels are untouched, so two unchanged versions of a layer must still compare
/// equal.
fn layer_content(kra: &[u8], image: &str, files: &HashSet<String>) -> Result<Vec<Vec<u8>>> {
    let prefix = format!("{image}/layers/");
    let mut zip = ZipArchive::new(Cursor::new(kra)).map_err(zip_err)?;
    let mut out = Vec::new();
    for i in 0..zip.len() {
        // Match on the central directory's name; only a match is worth opening.
        let wanted = zip.name_for_index(i).is_some_and(|name| {
            name.strip_prefix(&prefix).is_some_and(|rest| {
                let split = rest.find(['.', '/']).unwrap_or(rest.len());
                files.contains(&rest[..split])
            })
        });
        if !wanted {
            continue;
        }
        let mut f = zip.by_index(i).map_err(zip_err)?;
        if f.is_dir() {
            continue;
        }
        let buf = crate::repo::read_entry_capped(&mut f)?;
        out.push(canon_entry(buf));
    }
    out.sort();
    Ok(out)
}

/// Canonical, order-independent form of one layer data entry. A tiled paint blob becomes its tiles
/// sorted by position — Krita's tile *order* within a layer's data file isn't stable across saves,
/// so two saves that wrote the same tiles in a different order (and thus reconstruct to different
/// bytes) must still compare equal. Anything that isn't a tile block (`.defaultpixel`, `.icc`,
/// shape-layer SVG, …) is compared verbatim.
fn canon_entry(bytes: Vec<u8>) -> Vec<u8> {
    let Ok(block) = crate::tiles::parse(&bytes) else {
        return bytes;
    };
    let mut tiles: Vec<&crate::tiles::Tile> = block.tiles.iter().collect();
    tiles.sort_by_key(|t| (t.x, t.y));
    let mut out = block.header.into_bytes();
    for t in tiles {
        out.extend_from_slice(
            format!("\n{},{},{},{}\n", t.x, t.y, t.compression, t.data.len()).as_bytes(),
        );
        out.extend_from_slice(&t.data);
    }
    out
}

/// `name`, then `name [2]`, `name [3]`, … until one isn't taken.
fn unique_name(name: &str, taken: &HashSet<String>) -> String {
    (2..)
        .map(|n| format!("{name} [{n}]"))
        .find(|c| !taken.contains(c))
        .unwrap()
}

/// A uuid-shaped `{8-4-4-4-12}` id derived from a seed — no `uuid` crate, and stable/unique
/// enough for layer identity (checked against the base's uuids by the caller).
fn fresh_uuid(seed: &str, ctr: u64) -> String {
    let hex = blake3::hash(format!("kvc-merge\0{seed}\0{ctr}").as_bytes()).to_hex();
    let s = &hex[..32];
    format!(
        "{{{}-{}-{}-{}-{}}}",
        &s[0..8],
        &s[8..12],
        &s[12..16],
        &s[16..20],
        &s[20..32]
    )
}

/// Replace the value of the first ` name="…"` attribute in an opening tag. Leading space anchors
/// it to a real attribute boundary (so it never matches inside `filename="…"`). The closing quote
/// is unambiguous because a literal `"` in a value is always written `&quot;`. `None` if absent.
fn set_open_name(open_tag: &str, escaped_new: &str) -> Option<String> {
    let key = " name=\"";
    let vstart = open_tag.find(key)? + key.len();
    let vend = vstart + open_tag[vstart..].find('"')?;
    Some(format!(
        "{}{}{}",
        &open_tag[..vstart],
        escaped_new,
        &open_tag[vend..]
    ))
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

// --- three-way layer merge (branch merges) ------------------------------------------------

/// Result of [`merge_three_way`]: the merged `.kra` and whether any layer needed a judgement call.
pub struct ThreeWay {
    pub bytes: Vec<u8>,
    /// `true` when both sides changed the same layer (both versions are kept, the incoming one
    /// renamed), one side deleted a layer the other edited (the edit is kept), or the incoming
    /// side's changes were outside the layer stack and couldn't be carried over.
    pub conflicted: bool,
}

/// One top-level layer of the merged stack: kept from `ours` verbatim, or taken from `theirs`.
enum Slot {
    Ours(usize),
    /// Index into theirs' top-level layers, plus a new name when it's a conflict copy (which
    /// also forces fresh uuids so it doesn't share an identity with the layer it sits beside).
    Theirs(usize, Option<String>),
}

/// Image attributes a branch can legitimately change outside the layer stack (canvas resize,
/// resolution change), carried over when only the incoming side changed them.
const IMAGE_ATTRS: &[&str] = &["width", "height", "x-res", "y-res"];

/// Three-way merge of a `.kra` changed on both branches, at **top-level layer** granularity.
///
/// `base` is the merge base, `ours` the current branch's version (the document the result is
/// built from — everything outside the layer stack comes from it), `theirs` the branch being
/// merged in. Layers are matched by uuid and compared on content + meaningful metadata, the same
/// test [`merge_layers`] uses:
///
/// - changed only on one side → that side's version;
/// - added on either side → kept, placed below its upper neighbour from that side's stack;
/// - deleted on one side and untouched on the other → deleted;
/// - deleted on one side, edited on the other → the edit is kept (conflict);
/// - edited differently on both sides → both kept, the incoming copy directly above ours and
///   renamed `"<name> (<theirs_label>)"` (conflict) so the artist picks by hand.
///
/// No layer is ever lost. The composite and thumbnail are dropped, as in [`crate::stage`]: they'd
/// show `ours`, and both are regenerable.
pub fn merge_three_way(
    base: &[u8],
    ours: &[u8],
    theirs: &[u8],
    theirs_label: &str,
) -> Result<ThreeWay> {
    let docs = [
        read_entry(base, "maindoc.xml")?,
        read_entry(ours, "maindoc.xml")?,
        read_entry(theirs, "maindoc.xml")?,
    ];
    let xmls: Vec<&str> = docs
        .iter()
        .map(|d| std::str::from_utf8(d).map_err(|_| fail("maindoc.xml is not UTF-8")))
        .collect::<Result<_>>()?;
    let opts = roxmltree::ParsingOptions {
        allow_dtd: true,
        ..Default::default()
    };
    let trees: Vec<roxmltree::Document> = xmls
        .iter()
        .map(|x| {
            roxmltree::Document::parse_with_options(x, opts)
                .map_err(|e| fail(&format!("maindoc: {e}")))
        })
        .collect::<Result<_>>()?;
    let (ours_xml, theirs_xml) = (xmls[1], xmls[2]);
    let images: Vec<roxmltree::Node> = trees.iter().map(image_node).collect::<Result<_>>()?;
    let (base_img, ours_img, theirs_img) = (images[0], images[1], images[2]);

    if ours_img.attribute("colorspacename") != theirs_img.attribute("colorspacename") {
        return Err(fail("the two branches use different color spaces"));
    }
    let names: Vec<&str> = images
        .iter()
        .map(|i| i.attribute("name").unwrap_or(""))
        .collect();
    let (ours_name, theirs_name) = (names[1], names[2]);

    fn top<'a>(img: roxmltree::Node<'a, 'a>) -> Result<Vec<roxmltree::Node<'a, 'a>>> {
        Ok(layers_node_with(img, fail)?
            .children()
            .filter(|n| n.is_element() && n.has_tag_name("layer"))
            .collect())
    }
    let base_top = top(base_img)?;
    let ours_top = top(ours_img)?;
    let theirs_top = top(theirs_img)?;

    // (signature, canonical content) of a layer — what "changed" is measured on.
    type Fp = (String, Vec<Vec<u8>>);
    let fp = |kra: &[u8], image: &str, layer: roxmltree::Node| -> Result<Fp> {
        let files: HashSet<String> = subtree_attr(layer, "filename").into_iter().collect();
        Ok((layer_sig(layer), layer_content(kra, image, &files)?))
    };
    let index =
        |kra: &[u8], image: &str, layers: &[roxmltree::Node]| -> Result<HashMap<String, Fp>> {
            let mut out = HashMap::new();
            for l in layers {
                if let Some(u) = l.attribute("uuid") {
                    out.insert(u.to_string(), fp(kra, image, *l)?);
                }
            }
            Ok(out)
        };
    let base_fp = index(base, names[0], &base_top)?;
    let ours_fp = index(ours, ours_name, &ours_top)?;
    let theirs_fp = index(theirs, theirs_name, &theirs_top)?;
    let ours_pos = |u: &str| ours_top.iter().position(|l| l.attribute("uuid") == Some(u));

    let mut conflicted = false;
    // Whether their side changed anything this merge can see (layers or canvas), whether or not
    // ours already has the same change. Only "changed nothing visible here" is suspicious.
    let mut they_changed = false;
    let mut slots: Vec<Slot> = (0..ours_top.len()).map(Slot::Ours).collect();
    let find_ours = |slots: &[Slot], i: usize| {
        slots
            .iter()
            .position(|s| matches!(s, Slot::Ours(j) if *j == i))
    };

    // Deleted on their side: drop it from ours too, unless ours edited it since the base.
    for (u, b) in &base_fp {
        if theirs_fp.contains_key(u) {
            continue;
        }
        they_changed = true;
        if let (Some(i), Some(o)) = (ours_pos(u), ours_fp.get(u)) {
            if o == b {
                if let Some(at) = find_ours(&slots, i) {
                    slots.remove(at);
                }
            } else {
                conflicted = true;
            }
        }
    }

    // Walk their stack top-first; `last` is the slot of the previous (upper) layer, so a layer
    // only they have lands right below its upper neighbour.
    let mut last: Option<usize> = None;
    for (ti, t) in theirs_top.iter().enumerate() {
        let u = t.attribute("uuid").unwrap_or("");
        let (b, o, th) = (base_fp.get(u), ours_fp.get(u), theirs_fp.get(u));
        let oi = ours_pos(u).filter(|_| !u.is_empty());
        let at_ours = oi.and_then(|i| find_ours(&slots, i));

        let unchanged_by_them = b.is_some() && b == th;
        if !unchanged_by_them {
            they_changed = true;
        }
        if unchanged_by_them || (o.is_some() && o == th) {
            // Nothing new from them (or both made the identical change): ours stands.
            if at_ours.is_some() {
                last = at_ours;
            }
            continue;
        }
        match at_ours {
            Some(at) if b.is_some() && b == o => {
                // Only they changed it: take theirs in place.
                slots[at] = Slot::Theirs(ti, None);
                last = Some(at);
            }
            Some(at) => {
                // Both changed it (or both added the same uuid differently): keep both.
                conflicted = true;
                let name = t.attribute("name").unwrap_or("Layer");
                slots.insert(
                    at,
                    Slot::Theirs(ti, Some(format!("{name} ({theirs_label})"))),
                );
                last = Some(at + 1);
            }
            None => {
                // Added by them, or deleted by us but edited by them (keep the edit).
                if b.is_some() {
                    conflicted = true;
                }
                let at = last.map_or(0, |l| l + 1);
                slots.insert(at, Slot::Theirs(ti, None));
                last = Some(at);
            }
        }
    }

    // Canvas-level attributes only they changed.
    let mut image_sets: Vec<(&str, &str)> = Vec::new();
    for k in IMAGE_ATTRS {
        let (b, o, t) = (
            base_img.attribute(*k),
            ours_img.attribute(*k),
            theirs_img.attribute(*k),
        );
        if t != b {
            they_changed = true;
        }
        if t != b && t != o {
            if o == b {
                if let Some(t) = t {
                    image_sets.push((k, t));
                }
            } else {
                conflicted = true;
            }
        }
    }
    if !they_changed {
        // Their copy of the file differs from the base, but nothing in the layer stack or canvas
        // does: the difference is somewhere this merge can't carry. Keep ours, and say so.
        // (A change ours already made identically is *not* this case: there's nothing to carry.)
        conflicted = true;
    }

    // --- ids: what the surviving ours layers hold, so incoming layers never collide --------
    let kept_ours: Vec<usize> = slots
        .iter()
        .filter_map(|s| match s {
            Slot::Ours(i) => Some(*i),
            _ => None,
        })
        .collect();
    let mut taken_uuids: HashSet<String> = HashSet::new();
    let mut kept_files: HashSet<String> = HashSet::new();
    for i in &kept_ours {
        taken_uuids.extend(descendant_attr(ours_top[*i], "uuid"));
        kept_files.extend(descendant_attr(ours_top[*i], "filename"));
    }
    // Data files of ours layers that left the stack: dropped from the archive, and free to reuse.
    let mut dropped_files: HashSet<String> = HashSet::new();
    for (i, l) in ours_top.iter().enumerate() {
        if !kept_ours.contains(&i) {
            dropped_files.extend(
                descendant_attr(*l, "filename")
                    .into_iter()
                    .filter(|f| !kept_files.contains(f)),
            );
        }
    }
    let mut taken_files: HashSet<String> = kept_files.clone();
    taken_files.extend(
        archive_layer_files(ours, ours_name)?
            .into_iter()
            .filter(|f| !dropped_files.contains(f)),
    );
    let mut next_fn = 1 + taken_files
        .iter()
        .chain(dropped_files.iter())
        .filter_map(|f| f.strip_prefix("layer").and_then(|n| n.parse::<u64>().ok()))
        .max()
        .unwrap_or(0);
    let mut uid_ctr: u64 = 0;
    let mut file_renames: Vec<(String, String)> = Vec::new();

    let mut frags: Vec<String> = Vec::with_capacity(slots.len());
    for slot in &slots {
        match slot {
            Slot::Ours(i) => frags.push(ours_xml[ours_top[*i].range()].to_string()),
            Slot::Theirs(ti, rename) => {
                let layer = theirs_top[*ti];
                let mut frag = theirs_xml[layer.range()].to_string();
                // Filenames: keep theirs' where free (keeps tile dedup against history).
                let mut fmap: HashMap<String, String> = HashMap::new();
                for old in subtree_attr(layer, "filename") {
                    let new = if taken_files.contains(&old) {
                        loop {
                            let cand = format!("layer{next_fn}");
                            next_fn += 1;
                            if !taken_files.contains(&cand) {
                                break cand;
                            }
                        }
                    } else {
                        old.clone()
                    };
                    taken_files.insert(new.clone());
                    file_renames.push((old.clone(), new.clone()));
                    fmap.insert(old, new);
                }
                // uuids: keep the layer's identity unless it's a conflict copy or collides.
                let mut umap: HashMap<String, String> = HashMap::new();
                for old in subtree_attr(layer, "uuid") {
                    let new = if rename.is_some() || taken_uuids.contains(&old) {
                        loop {
                            let cand = fresh_uuid(&old, uid_ctr);
                            uid_ctr += 1;
                            if !taken_uuids.contains(&cand) {
                                break cand;
                            }
                        }
                    } else {
                        old.clone()
                    };
                    taken_uuids.insert(new.clone());
                    umap.insert(old, new);
                }
                frag = remap_attr(&frag, "filename", &fmap);
                frag = remap_attr(&frag, "uuid", &umap);
                if let Some(new_name) = rename {
                    let gt = frag.find('>').unwrap_or(frag.len());
                    if let Some(open) = set_open_name(&frag[..gt], &xml_escape(new_name)) {
                        frag = format!("{open}{}", &frag[gt..]);
                    }
                }
                frags.push(frag);
            }
        }
    }

    // --- splice the new stack into ours' maindoc -------------------------------------------
    let ours_layers = layers_node(ours_img)?;
    let open_end = layers_insert_at(ours_xml, ours_layers, fail)?;
    let lr = ours_layers.range();
    if ours_xml[..lr.end].ends_with("/>") {
        return Err(fail("<layers> is empty"));
    }
    let close_start = lr.start
        + ours_xml[lr.clone()]
            .rfind("</")
            .ok_or_else(|| fail("<layers> tag is malformed"))?;

    let img_start = ours_img.range().start;
    let img_gt = img_start
        + ours_xml[img_start..]
            .find('>')
            .ok_or_else(|| fail("<IMAGE> tag is malformed"))?;
    let mut img_open = ours_xml[img_start..img_gt].to_string();
    for (k, v) in &image_sets {
        img_open = set_open_attr(&img_open, k, v).unwrap_or(img_open);
    }

    let mut merged =
        String::with_capacity(ours_xml.len() + frags.iter().map(String::len).sum::<usize>());
    merged.push_str(&ours_xml[..img_start]);
    merged.push_str(&img_open);
    merged.push_str(&ours_xml[img_gt..open_end]);
    for f in &frags {
        merged.push('\n');
        merged.push_str(f);
    }
    merged.push('\n');
    merged.push_str(&ours_xml[close_start..]);

    let bytes = repackage_three_way(
        ours,
        theirs,
        &merged,
        ours_name,
        theirs_name,
        &file_renames,
        &dropped_files,
    )?;
    Ok(ThreeWay { bytes, conflicted })
}

/// Like [`repackage`], for [`merge_three_way`]: ours' entries minus the data files of layers that
/// left the stack and minus the (stale) composite + thumbnail, then theirs' files under their
/// assigned names.
fn repackage_three_way(
    ours: &[u8],
    theirs: &[u8],
    merged_maindoc: &str,
    ours_image: &str,
    theirs_image: &str,
    file_renames: &[(String, String)],
    dropped: &HashSet<String>,
) -> Result<Vec<u8>> {
    let mut ours_zip = ZipArchive::new(Cursor::new(ours)).map_err(zip_err)?;
    let mut theirs_zip = ZipArchive::new(Cursor::new(theirs)).map_err(zip_err)?;
    let rename: HashMap<&str, &str> = file_renames
        .iter()
        .map(|(o, n)| (o.as_str(), n.as_str()))
        .collect();
    let ours_prefix = format!("{ours_image}/layers/");
    let theirs_prefix = format!("{theirs_image}/layers/");
    let component = |rest: &str| rest[..rest.find(['.', '/']).unwrap_or(rest.len())].to_string();

    let mut zw = zip::ZipWriter::new(Cursor::new(Vec::new()));
    for i in 0..ours_zip.len() {
        let f = ours_zip.by_index_raw(i).map_err(zip_err)?;
        if f.is_dir() {
            continue;
        }
        let name = f.name().to_string();
        if name == "mergedimage.png" || name == "preview.png" {
            continue;
        }
        if name
            .strip_prefix(&ours_prefix)
            .is_some_and(|rest| dropped.contains(&component(rest)))
        {
            continue;
        }
        if name == "maindoc.xml" {
            drop(f);
            zw.start_file("maindoc.xml", opts("maindoc.xml"))
                .map_err(zip_err)?;
            zw.write_all(merged_maindoc.as_bytes())?;
        } else {
            zw.raw_copy_file(f).map_err(zip_err)?;
        }
    }
    for i in 0..theirs_zip.len() {
        let Some(new_name) = theirs_zip.name_for_index(i).and_then(|name| {
            let rest = name.strip_prefix(&theirs_prefix)?;
            let split = rest.find(['.', '/']).unwrap_or(rest.len());
            let new_fn = rename.get(&rest[..split])?;
            Some(format!("{ours_prefix}{new_fn}{}", &rest[split..]))
        }) else {
            continue;
        };
        let f = theirs_zip.by_index_raw(i).map_err(zip_err)?;
        if f.is_dir() {
            continue;
        }
        zw.raw_copy_file_rename(f, new_name).map_err(zip_err)?;
    }
    Ok(zw.finish().map_err(zip_err)?.into_inner())
}

/// Rewrite every ` key="old"` attribute in `xml` whose value is in `map`, in a single pass — so a
/// rename chain (`layer1→layer2`, `layer2→layer3`) can't apply twice. The key must follow
/// whitespace, so `name` never matches inside `filename`.
fn remap_attr(xml: &str, key: &str, map: &HashMap<String, String>) -> String {
    if map.iter().all(|(o, n)| o == n) {
        return xml.to_string();
    }
    let needle = format!("{key}=\"");
    let mut out = String::with_capacity(xml.len());
    let mut rest = xml;
    while let Some(p) = rest.find(&needle) {
        let boundary = rest[..p].chars().last().is_some_and(char::is_whitespace);
        let vstart = p + needle.len();
        let Some(vlen) = rest[vstart..].find('"') else {
            break;
        };
        out.push_str(&rest[..vstart]);
        let value = &rest[vstart..vstart + vlen];
        match map.get(value).filter(|_| boundary) {
            Some(new) => out.push_str(new),
            None => out.push_str(value),
        }
        rest = &rest[vstart + vlen..];
    }
    out.push_str(rest);
    out
}

/// Set (or add) attribute `key` in an opening tag (without its closing `>`).
fn set_open_attr(open_tag: &str, key: &str, value: &str) -> Option<String> {
    let needle = format!(" {key}=\"");
    let escaped = xml_escape(value);
    match open_tag.find(&needle) {
        Some(p) => {
            let vstart = p + needle.len();
            let vend = vstart + open_tag[vstart..].find('"')?;
            Some(format!(
                "{}{}{}",
                &open_tag[..vstart],
                escaped,
                &open_tag[vend..]
            ))
        }
        None => {
            let trimmed = open_tag.trim_end_matches('/');
            Some(format!(
                "{trimmed} {key}=\"{escaped}\"{}",
                &open_tag[trimmed.len()..]
            ))
        }
    }
}
