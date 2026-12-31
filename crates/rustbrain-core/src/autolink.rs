//! Orphan detection and soft auto-links (algorithmic, low weight).
//!
//! **Explicit** edges (`relates_to`, `anchors`, …) are user/agent-authored.
//! **Auto** edges use `relation_type` values prefixed with `auto_` and lower
//! weights so context hops prefer human links.

use crate::error::Result;
use crate::storage::Database;
use crate::types::{Edge, Node, NodeType};
use chrono::Utc;
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

/// Soft edge: same filename stem under different paths (e.g. goals/x.md ↔ concepts/x.md).
pub const REL_AUTO_FILENAME: &str = "auto_filename";
/// Soft edge: shared tag (excluding note-type tags and the `scope:<id>` tags sync adds).
pub const REL_AUTO_TAG: &str = "auto_tag";

/// Default weight for filename-stem matches.
pub const WEIGHT_AUTO_FILENAME: f32 = 0.40;
/// Default weight for shared-tag matches.
pub const WEIGHT_AUTO_TAG: f32 = 0.25;

/// Relation discriminator for compact deduplication keys.
const REL_CODE_FILENAME: u8 = 0;
const REL_CODE_TAG: u8 = 1;

/// True when `relation_type` is a soft auto-link.
pub fn is_auto_relation(relation_type: &str) -> bool {
    relation_type.starts_with("auto_")
}

/// True when the relation is user/agent-authored (not auto).
pub fn is_explicit_relation(relation_type: &str) -> bool {
    !is_auto_relation(relation_type)
}

/// A note with no explicit (non-auto) graph edges.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OrphanNote {
    /// Node id.
    pub id: String,
    /// Domain type.
    pub node_type: String,
    /// Title.
    pub title: String,
    /// Repo-relative path if known.
    pub file_path: Option<String>,
    /// Suggested soft links (not yet written unless auto-link is run).
    pub suggestions: Vec<AutoLinkSuggestion>,
}

/// One proposed or applied soft edge endpoint.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AutoLinkSuggestion {
    /// Other node id.
    pub target_id: String,
    /// Other node title (best-effort).
    pub target_title: String,
    /// Other path if known.
    pub target_path: Option<String>,
    /// `auto_filename` / `auto_tag` / …
    pub relation_type: String,
    /// Soft weight.
    pub weight: f32,
    /// Human-readable reason.
    pub reason: String,
}

/// Report from [`run_auto_link`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AutoLinkReport {
    /// Edges inserted or updated this run.
    pub edges_upserted: usize,
    /// Unique undirected pairs considered.
    pub pairs_considered: usize,
    /// Target scope description.
    pub scope: String,
    /// Sample of applied links (up to 50).
    pub applied: Vec<AutoLinkSuggestion>,
}

/// Filename stem for auto-filename matching (`docs/goals/rust-fluency.md` → `rust-fluency`).
pub fn path_stem(file_path: &str) -> Option<String> {
    let p = Path::new(file_path);
    let stem = p.file_stem()?.to_str()?.to_ascii_lowercase();
    if stem.is_empty() || stem == "readme" || stem == "template" {
        return None;
    }
    // Ignore common generated / index stems
    if stem.contains("generated") || stem == "from-readme" || stem == "bootstrap-checklist" {
        return None;
    }
    Some(stem)
}

/// Tags that say what kind of note this is or where it lives, not what it is about.
///
/// Sync writes a `scope:<id>` tag on notes for search, so linking on it would join
/// every pair of notes in the scope.
fn trivial_tag(tag: &str) -> bool {
    let tag = tag.to_ascii_lowercase();
    if tag.starts_with("scope:") {
        return true;
    }
    matches!(
        tag.as_str(),
        "goal"
            | "adr"
            | "concept"
            | "symbol"
            | "reference"
            | "edge_case"
            | "alternative"
            | "analysis"
            | "readme"
            | "generated"
            | "index"
    )
}

/// True when a node participates in note-level orphan detection and auto-linking.
fn is_note_node(n: &Node) -> bool {
    matches!(
        n.node_type,
        NodeType::Goal
            | NodeType::Adr
            | NodeType::Concept
            | NodeType::Analysis
            | NodeType::EdgeCase
            | NodeType::Reference
            | NodeType::Alternative
            | NodeType::Changelog
            | NodeType::Plan
    ) || matches!(
        n.id.as_str(),
        crate::hubs::HUB_README
            | crate::hubs::HUB_CHANGELOG
            | crate::hubs::HUB_ROADMAP
            | crate::hubs::HUB_BACKLOG
    )
}

/// Precomputed inverted index over all note nodes, keyed by compact `u32` indices
/// into the `notes` slice. Built with a single bulk tag query to avoid O(N²) SQLite
/// round-trips during orphan listing and auto-linking.
struct NoteIndex<'a> {
    id_to_idx: HashMap<&'a str, u32>,
    /// Per-note filename stem (aligned with `notes`).
    stems: Vec<Option<String>>,
    /// Filename stem → note indices sharing that stem (in ascending `id` order).
    by_stem: HashMap<String, Vec<u32>>,
    /// Lowercased non-trivial tag → sorted, deduplicated note indices.
    by_tag: HashMap<String, Vec<u32>>,
    /// Per-note non-trivial tags as `(lowercased, original)`, in DB tag order.
    tags_by_note: Vec<Vec<(String, String)>>,
}

impl<'a> NoteIndex<'a> {
    fn build(db: &Database, notes: &'a [Node]) -> Result<Self> {
        let mut id_to_idx: HashMap<&'a str, u32> = HashMap::with_capacity(notes.len());
        let mut stems: Vec<Option<String>> = Vec::with_capacity(notes.len());
        let mut by_stem: HashMap<String, Vec<u32>> = HashMap::new();

        for (i, n) in notes.iter().enumerate() {
            let idx = i as u32;
            id_to_idx.insert(n.id.as_str(), idx);
            let stem = n.file_path.as_deref().and_then(path_stem);
            if let Some(ref s) = stem {
                by_stem.entry(s.clone()).or_default().push(idx);
            }
            stems.push(stem);
        }

        let mut tags_by_note: Vec<Vec<(String, String)>> = vec![Vec::new(); notes.len()];
        let mut by_tag: HashMap<String, Vec<u32>> = HashMap::new();

        // Single bulk scan of node_tags instead of O(N) or O(N^2) per-node queries.
        let raw_tags: Vec<(String, String)> = db.with_transaction(|conn| {
            let mut stmt =
                conn.prepare("SELECT node_id, tag FROM node_tags ORDER BY node_id, tag")?;
            let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r?);
            }
            Ok(out)
        })?;

        for (node_id, tag) in raw_tags {
            let Some(&idx) = id_to_idx.get(node_id.as_str()) else {
                continue;
            };
            if trivial_tag(&tag) {
                continue;
            }
            let lower = tag.to_ascii_lowercase();
            let entry = by_tag.entry(lower.clone()).or_default();
            if entry.last().copied() != Some(idx) {
                entry.push(idx);
            }
            tags_by_note[idx as usize].push((lower, tag));
        }

        for list in by_tag.values_mut() {
            list.sort_unstable();
            list.dedup();
        }

        Ok(Self {
            id_to_idx,
            stems,
            by_stem,
            by_tag,
            tags_by_note,
        })
    }

    fn suggest_for_idx(&self, idx: u32, notes: &[Node]) -> Vec<AutoLinkSuggestion> {
        let mut suggestions = Vec::new();

        // Filename stem matches
        if let Some(stem) = &self.stems[idx as usize] {
            if let Some(group) = self.by_stem.get(stem) {
                for &other_idx in group {
                    if other_idx == idx {
                        continue;
                    }
                    let other = &notes[other_idx as usize];
                    suggestions.push(AutoLinkSuggestion {
                        target_id: other.id.clone(),
                        target_title: other.title.clone(),
                        target_path: other.file_path.clone(),
                        relation_type: REL_AUTO_FILENAME.into(),
                        weight: WEIGHT_AUTO_FILENAME,
                        reason: format!("same filename stem `{stem}`"),
                    });
                }
            }
        }

        // Shared tags
        let my_tags = &self.tags_by_note[idx as usize];
        if !my_tags.is_empty() {
            let my_set: HashSet<&str> = my_tags.iter().map(|(l, _)| l.as_str()).collect();
            let mut candidate_indices: Vec<u32> = Vec::new();
            for lower in &my_set {
                if let Some(group) = self.by_tag.get(*lower) {
                    for &other_idx in group {
                        if other_idx != idx {
                            candidate_indices.push(other_idx);
                        }
                    }
                }
            }
            candidate_indices.sort_unstable();
            candidate_indices.dedup();

            for other_idx in candidate_indices {
                let shared: Vec<&str> = self.tags_by_note[other_idx as usize]
                    .iter()
                    .filter(|(l, _)| my_set.contains(l.as_str()))
                    .map(|(_, orig)| orig.as_str())
                    .collect();
                if shared.is_empty() {
                    continue;
                }
                let other = &notes[other_idx as usize];
                suggestions.push(AutoLinkSuggestion {
                    target_id: other.id.clone(),
                    target_title: other.title.clone(),
                    target_path: other.file_path.clone(),
                    relation_type: REL_AUTO_TAG.into(),
                    weight: WEIGHT_AUTO_TAG,
                    reason: format!("shared tag(s): {}", shared.join(", ")),
                });
            }
        }

        sort_and_cap_suggestions(&mut suggestions);
        suggestions
    }

    /// Fallback for a targeted node that is not in the note list (e.g. a symbol node id).
    fn suggest_for_external(
        &self,
        db: &Database,
        node: &Node,
        notes: &[Node],
    ) -> Result<Vec<AutoLinkSuggestion>> {
        let mut suggestions = Vec::new();

        if let Some(stem) = node.file_path.as_deref().and_then(path_stem) {
            if let Some(group) = self.by_stem.get(&stem) {
                for &other_idx in group {
                    let other = &notes[other_idx as usize];
                    if other.id == node.id {
                        continue;
                    }
                    suggestions.push(AutoLinkSuggestion {
                        target_id: other.id.clone(),
                        target_title: other.title.clone(),
                        target_path: other.file_path.clone(),
                        relation_type: REL_AUTO_FILENAME.into(),
                        weight: WEIGHT_AUTO_FILENAME,
                        reason: format!("same filename stem `{stem}`"),
                    });
                }
            }
        }

        let my_set: HashSet<String> = db
            .get_tags_for(&node.id)?
            .into_iter()
            .filter(|t| !trivial_tag(t))
            .map(|t| t.to_ascii_lowercase())
            .collect();
        if !my_set.is_empty() {
            let mut candidate_indices: Vec<u32> = Vec::new();
            for lower in &my_set {
                if let Some(group) = self.by_tag.get(lower) {
                    candidate_indices.extend_from_slice(group);
                }
            }
            candidate_indices.sort_unstable();
            candidate_indices.dedup();

            for other_idx in candidate_indices {
                let other = &notes[other_idx as usize];
                if other.id == node.id {
                    continue;
                }
                let shared: Vec<&str> = self.tags_by_note[other_idx as usize]
                    .iter()
                    .filter(|(l, _)| my_set.contains(l.as_str()))
                    .map(|(_, orig)| orig.as_str())
                    .collect();
                if shared.is_empty() {
                    continue;
                }
                suggestions.push(AutoLinkSuggestion {
                    target_id: other.id.clone(),
                    target_title: other.title.clone(),
                    target_path: other.file_path.clone(),
                    relation_type: REL_AUTO_TAG.into(),
                    weight: WEIGHT_AUTO_TAG,
                    reason: format!("shared tag(s): {}", shared.join(", ")),
                });
            }
        }

        sort_and_cap_suggestions(&mut suggestions);
        Ok(suggestions)
    }
}

fn sort_and_cap_suggestions(suggestions: &mut Vec<AutoLinkSuggestion>) {
    suggestions.sort_by(|a, b| {
        b.weight
            .partial_cmp(&a.weight)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.target_id.cmp(&b.target_id))
    });
    suggestions.truncate(24);
}

/// List non-symbol notes that have zero **explicit** edges (auto edges ignored).
pub fn list_orphan_notes(db: &Database) -> Result<Vec<OrphanNote>> {
    let notes = list_note_nodes(db)?;
    let explicit = explicit_degree(db)?;
    let index = NoteIndex::build(db, &notes)?;
    let mut out = Vec::new();
    for (i, n) in notes.iter().enumerate() {
        let deg = explicit.get(&n.id).copied().unwrap_or(0);
        if deg > 0 {
            continue;
        }
        // Skip pure scaffold ids for the orphan list noise (still linkable via --auto path)
        if is_noise_orphan_id(&n.id) {
            continue;
        }
        let suggestions = index.suggest_for_idx(i as u32, &notes);
        out.push(OrphanNote {
            id: n.id.clone(),
            node_type: n.node_type.as_str().to_string(),
            title: n.title.clone(),
            file_path: n.file_path.clone(),
            suggestions,
        });
    }
    out.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(out)
}

fn is_noise_orphan_id(id: &str) -> bool {
    let id = id.to_lowercase();
    id.contains("template")
        || id.contains("bootstrap")
        || id.contains("module-map.generated")
        || id == "agents"
        || id.ends_with("/agents")
        || id == "docs/goals/readme"
}

fn list_note_nodes(db: &Database) -> Result<Vec<Node>> {
    let mut nodes = db.get_all_nodes()?;
    nodes.retain(is_note_node);
    Ok(nodes)
}

fn explicit_degree(db: &Database) -> Result<HashMap<String, usize>> {
    let edges = db.get_all_edges()?;
    let mut deg: HashMap<String, usize> = HashMap::new();
    for e in edges {
        if !is_explicit_relation(&e.relation_type) {
            continue;
        }
        *deg.entry(e.source_id).or_default() += 1;
        *deg.entry(e.target_id).or_default() += 1;
    }
    Ok(deg)
}

/// Create soft auto-links for all orphans, or for one file/path/node id.
///
/// When `target` is `None`, processes every orphan (plus always applies
/// filename-stem matches among all notes so `goals/x.md` ↔ `concepts/x.md`
/// even if neither was classified orphan).
pub fn run_auto_link(db: &Database, target: Option<&Path>) -> Result<AutoLinkReport> {
    let all = list_note_nodes(db)?;
    let index = NoteIndex::build(db, &all)?;
    let now = Utc::now().timestamp();
    let mut applied = Vec::new();
    let edges_upserted: usize;
    let pairs_considered: usize;

    let scope = if let Some(t) = target {
        let focus = resolve_target_node(db, t, &all)?;
        let suggestions = match index.id_to_idx.get(focus.id.as_str()).copied() {
            Some(idx) => index.suggest_for_idx(idx, &all),
            None => index.suggest_for_external(db, &focus, &all)?,
        };
        let mut pairs: HashSet<(&str, &str, &str)> = HashSet::with_capacity(suggestions.len());
        edges_upserted = db.with_transaction(|conn| {
            // Clear prior auto edges involving this node so re-run is idempotent.
            conn.execute(
                "DELETE FROM edges WHERE relation_type LIKE 'auto_%' AND (source_id = ?1 OR target_id = ?1)",
                [focus.id.as_str()],
            )?;
            let mut n = 0usize;
            for s in &suggestions {
                if focus.id == s.target_id {
                    continue;
                }
                let (lo, hi) = if focus.id < s.target_id {
                    (focus.id.as_str(), s.target_id.as_str())
                } else {
                    (s.target_id.as_str(), focus.id.as_str())
                };
                if !pairs.insert((s.relation_type.as_str(), lo, hi)) {
                    continue;
                }
                n += insert_auto_pair_on(db, conn, lo, hi, &s.relation_type, s.weight, now)?;
            }
            Ok(n)
        })?;
        pairs_considered = pairs.len();
        applied = suggestions;
        format!("node {}", focus.id)
    } else {
        // Full rebuild of auto edges from filename + tags in one transaction.
        let mut pairs: HashSet<(u8, u32, u32)> = HashSet::new();
        edges_upserted = db.with_transaction(|conn| {
            conn.execute("DELETE FROM edges WHERE relation_type LIKE 'auto_%'", [])?;
            let mut n = 0usize;

            // Filename: group by stem
            for (stem, group) in &index.by_stem {
                if group.len() < 2 {
                    continue;
                }
                for i in 0..group.len() {
                    for j in (i + 1)..group.len() {
                        let a_idx = group[i];
                        let b_idx = group[j];
                        let (lo_idx, hi_idx) = if a_idx < b_idx {
                            (a_idx, b_idx)
                        } else {
                            (b_idx, a_idx)
                        };
                        if !pairs.insert((REL_CODE_FILENAME, lo_idx, hi_idx)) {
                            continue;
                        }
                        let a = &all[a_idx as usize];
                        let b = &all[b_idx as usize];
                        n += insert_auto_pair_on(
                            db,
                            conn,
                            &all[lo_idx as usize].id,
                            &all[hi_idx as usize].id,
                            REL_AUTO_FILENAME,
                            WEIGHT_AUTO_FILENAME,
                            now,
                        )?;
                        if applied.len() < 50 {
                            applied.push(AutoLinkSuggestion {
                                target_id: b.id.clone(),
                                target_title: b.title.clone(),
                                target_path: b.file_path.clone(),
                                relation_type: REL_AUTO_FILENAME.into(),
                                weight: WEIGHT_AUTO_FILENAME,
                                reason: format!(
                                    "same filename stem `{stem}` ({} ↔ {})",
                                    a.id, b.id
                                ),
                            });
                        }
                    }
                }
            }

            // Tags among all notes
            for (tag, uniq) in &index.by_tag {
                if uniq.len() < 2 {
                    continue;
                }
                for i in 0..uniq.len() {
                    for j in (i + 1)..uniq.len() {
                        let a_idx = uniq[i];
                        let b_idx = uniq[j];
                        let (lo_idx, hi_idx) = if a_idx < b_idx {
                            (a_idx, b_idx)
                        } else {
                            (b_idx, a_idx)
                        };
                        if !pairs.insert((REL_CODE_TAG, lo_idx, hi_idx)) {
                            continue;
                        }
                        let a = &all[a_idx as usize];
                        let b = &all[b_idx as usize];
                        n += insert_auto_pair_on(
                            db,
                            conn,
                            &all[lo_idx as usize].id,
                            &all[hi_idx as usize].id,
                            REL_AUTO_TAG,
                            WEIGHT_AUTO_TAG,
                            now,
                        )?;
                        if applied.len() < 50 {
                            applied.push(AutoLinkSuggestion {
                                target_id: b.id.clone(),
                                target_title: b.title.clone(),
                                target_path: b.file_path.clone(),
                                relation_type: REL_AUTO_TAG.into(),
                                weight: WEIGHT_AUTO_TAG,
                                reason: format!("shared tag `{tag}` ({} ↔ {})", a.id, b.id),
                            });
                        }
                    }
                }
            }

            Ok(n)
        })?;
        pairs_considered = pairs.len();
        "all notes (filename stems + shared tags)".into()
    };

    Ok(AutoLinkReport {
        edges_upserted,
        pairs_considered,
        scope,
        applied,
    })
}

fn insert_auto_pair_on(
    db: &Database,
    conn: &Connection,
    lo: &str,
    hi: &str,
    rel: &str,
    weight: f32,
    now: i64,
) -> Result<usize> {
    // Store both directions so CSR hops work either way.
    let mut n = 0;
    for (src, tgt) in [(lo, hi), (hi, lo)] {
        db.insert_edge_on(
            conn,
            &Edge {
                source_id: src.to_string(),
                target_id: tgt.to_string(),
                relation_type: rel.to_string(),
                weight,
                decay_rate: 0.0,
                created_at: now,
            },
        )?;
        n += 1;
    }
    Ok(n)
}

fn resolve_target_node(db: &Database, target: &Path, all: &[Node]) -> Result<Node> {
    let raw = target.to_string_lossy().replace('\\', "/");
    let raw = raw.trim_start_matches("./");

    // Exact node id
    if let Some(n) = db.get_node(raw)? {
        return Ok(n);
    }

    // Match file_path suffix / equality
    let candidates: Vec<&Node> = all
        .iter()
        .filter(|n| {
            n.file_path
                .as_ref()
                .map(|p| {
                    let p = p.replace('\\', "/");
                    p == raw || p.ends_with(raw) || p.ends_with(&format!("/{raw}"))
                })
                .unwrap_or(false)
        })
        .collect();
    if candidates.len() == 1 {
        return Ok(candidates[0].clone());
    }
    if candidates.len() > 1 {
        return Err(crate::error::BrainError::other(format!(
            "ambiguous path `{raw}` matches {} nodes",
            candidates.len()
        )));
    }

    // Try with docs/ prefix
    let with_docs = if raw.starts_with("docs/") {
        raw.to_string()
    } else {
        format!("docs/{raw}")
    };
    if let Some(n) = all.iter().find(|n| {
        n.file_path
            .as_ref()
            .map(|p| p.replace('\\', "/") == with_docs)
            .unwrap_or(false)
    }) {
        return Ok(n.clone());
    }

    Err(crate::error::BrainError::other(format!(
        "no note node found for `{raw}` — pass a path like docs/goals/foo.md or a node id"
    )))
}

/// Normalize a user path argument to something resolve_target can use.
pub fn normalize_target_arg(s: &str) -> PathBuf {
    PathBuf::from(s.trim().trim_start_matches("./"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::NodeType;

    fn note(id: &str, ty: NodeType, path: &str, title: &str) -> Node {
        Node {
            id: id.into(),
            node_type: ty,
            title: title.into(),
            file_path: Some(path.into()),
            symbol_hash: None,
            summary: Some(title.into()),
            content_hash: None,
            scope: crate::scopes::MAIN_SCOPE.to_string(),
            created_at: 1,
            updated_at: 1,
        }
    }

    #[test]
    fn path_stem_extracts_filename() {
        assert_eq!(
            path_stem("docs/goals/rust-fluency.md").as_deref(),
            Some("rust-fluency")
        );
        assert_eq!(
            path_stem("docs/concepts/rust-fluency.md").as_deref(),
            Some("rust-fluency")
        );
        assert!(path_stem("docs/adr/TEMPLATE.md").is_none());
    }

    #[test]
    fn filename_stem_auto_links_and_orphans() {
        let db = Database::open_in_memory().unwrap();
        let g = note(
            "docs/goals/rust-fluency",
            NodeType::Goal,
            "docs/goals/rust-fluency.md",
            "Rust fluency goal",
        );
        let c = note(
            "docs/concepts/rust-fluency",
            NodeType::Concept,
            "docs/concepts/rust-fluency.md",
            "Rust fluency deep dive",
        );
        db.insert_node(&g).unwrap();
        db.insert_node(&c).unwrap();
        db.index_fts(&g.id, &g.title, "goal body", "goal").unwrap();
        db.index_fts(&c.id, &c.title, "concept body", "concept")
            .unwrap();

        let orphans = list_orphan_notes(&db).unwrap();
        assert_eq!(orphans.len(), 2);
        assert!(orphans.iter().any(|o| o
            .suggestions
            .iter()
            .any(|s| s.relation_type == REL_AUTO_FILENAME)));

        let report = run_auto_link(&db, None).unwrap();
        assert!(report.edges_upserted >= 2);
        let edges = db.get_all_edges().unwrap();
        assert!(edges.iter().any(|e| e.relation_type == REL_AUTO_FILENAME));

        // After auto-link only, still orphan re: *explicit* edges
        let orphans2 = list_orphan_notes(&db).unwrap();
        assert_eq!(orphans2.len(), 2, "auto edges must not count as explicit");
    }

    #[test]
    fn targeted_auto_link_by_path() {
        let db = Database::open_in_memory().unwrap();
        let g = note(
            "docs/goals/foo",
            NodeType::Goal,
            "docs/goals/foo.md",
            "Foo goal",
        );
        let c = note(
            "docs/concepts/foo",
            NodeType::Concept,
            "docs/concepts/foo.md",
            "Foo concept",
        );
        db.insert_node(&g).unwrap();
        db.insert_node(&c).unwrap();
        let report = run_auto_link(&db, Some(Path::new("docs/goals/foo.md"))).unwrap();
        assert!(report.edges_upserted >= 2);
        assert!(report.scope.contains("docs/goals/foo"));
    }

    /// Insert a note, tag it, then assign its scope the way sync does.
    fn scoped_note(db: &Database, name: &str, scope: &str, tags: &[&str]) -> String {
        let id = format!("docs/concepts/{name}");
        let n = note(&id, NodeType::Concept, &format!("{id}.md"), name);
        db.insert_node(&n).unwrap();
        let tags: Vec<String> = tags.iter().map(|t| t.to_string()).collect();
        db.replace_node_tags(&id, &tags).unwrap();
        db.set_node_scope(&id, scope).unwrap();
        id
    }

    #[test]
    fn scope_tags_do_not_link_unrelated_notes() {
        let db = Database::open_in_memory().unwrap();
        for i in 0..5 {
            scoped_note(&db, &format!("core-{i}"), "core", &[]);
            scoped_note(&db, &format!("main-{i}"), crate::scopes::MAIN_SCOPE, &[]);
        }

        let report = run_auto_link(&db, None).unwrap();
        assert_eq!(report.edges_upserted, 0, "{:?}", report.applied);
        assert!(db.get_all_edges().unwrap().is_empty());

        let one = run_auto_link(&db, Some(Path::new("docs/concepts/core-0.md"))).unwrap();
        assert_eq!(one.edges_upserted, 0, "{:?}", one.applied);
    }

    #[test]
    fn real_shared_tag_still_links_across_scopes() {
        let db = Database::open_in_memory().unwrap();
        let a = scoped_note(&db, "wal", "core", &["storage"]);
        // Enough same-scope notes to fill the 24-suggestion cap ahead of `zz-backup`.
        for i in 0..30 {
            scoped_note(&db, &format!("filler-{i:02}"), "core", &[]);
        }
        let b = scoped_note(&db, "zz-backup", "cli", &["storage"]);

        let orphans = list_orphan_notes(&db).unwrap();
        let wal = orphans.iter().find(|o| o.id == a).unwrap();
        let targets: Vec<&str> = wal
            .suggestions
            .iter()
            .map(|s| s.target_id.as_str())
            .collect();
        assert_eq!(targets, [b.as_str()]);
        assert_eq!(wal.suggestions[0].reason, "shared tag(s): storage");

        run_auto_link(&db, None).unwrap();
        let edges = db.get_all_edges().unwrap();
        assert_eq!(edges.len(), 2, "one pair, both directions: {edges:?}");
        assert!(edges.iter().all(|e| e.relation_type == REL_AUTO_TAG));
    }

    #[test]
    fn multiple_shared_tags_and_mixed_case_deduped() {
        let db = Database::open_in_memory().unwrap();
        let a = scoped_note(&db, "alpha", "main", &["Rust", "rust", "Storage"]);
        let b = scoped_note(&db, "beta", "main", &["rust", "storage"]);

        let orphans = list_orphan_notes(&db).unwrap();
        let alpha = orphans.iter().find(|o| o.id == a).unwrap();
        assert_eq!(alpha.suggestions.len(), 1);
        assert_eq!(alpha.suggestions[0].target_id, b);
        assert_eq!(alpha.suggestions[0].reason, "shared tag(s): rust, storage");

        let report = run_auto_link(&db, None).unwrap();
        assert_eq!(report.pairs_considered, 1);
        assert_eq!(report.edges_upserted, 2);
    }

    #[test]
    fn filename_and_tag_overlap_emits_both_relations() {
        let db = Database::open_in_memory().unwrap();
        let g = note(
            "docs/goals/cache",
            NodeType::Goal,
            "docs/goals/cache.md",
            "Cache goal",
        );
        let c = note(
            "docs/concepts/cache",
            NodeType::Concept,
            "docs/concepts/cache.md",
            "Cache concept",
        );
        db.insert_node(&g).unwrap();
        db.insert_node(&c).unwrap();
        db.replace_node_tags(&g.id, &["perf".into()]).unwrap();
        db.replace_node_tags(&c.id, &["perf".into()]).unwrap();

        let orphans = list_orphan_notes(&db).unwrap();
        let goal = orphans.iter().find(|o| o.id == g.id).unwrap();
        assert_eq!(goal.suggestions.len(), 2);
        assert_eq!(goal.suggestions[0].relation_type, REL_AUTO_FILENAME);
        assert_eq!(goal.suggestions[1].relation_type, REL_AUTO_TAG);

        let report = run_auto_link(&db, None).unwrap();
        assert_eq!(report.pairs_considered, 2);
        assert_eq!(report.edges_upserted, 4);
    }
}
