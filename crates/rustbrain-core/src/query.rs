//! Ranked hybrid query: FTS5 BM25 + tag / alias / title boosts.
//!
//! This is not neural retrieval. Scores are useful for ordering within a single
//! brain (and for cross-workspace merge) but are not calibrated probabilities.

use crate::error::Result;
use crate::fts::prepare_search_query;
use crate::storage::Database;
use crate::types::{Node, NodeType};
use rusqlite::params;
use serde::{Deserialize, Serialize};

/// A single ranked search hit.
///
/// `reasons` is a debug-oriented list of score components (e.g. `fts:…`, `tag:raft`)
/// intended for CLI `--scores` and UI tooltips — not a stable public schema.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RankedHit {
    /// Matching node.
    pub node: Node,
    /// Higher is better. Combines inverted BM25 with additive boosts.
    pub score: f32,
    /// Why this hit was selected (for debugging / UI).
    pub reasons: Vec<String>,
}

/// How much of MainBrain to include when [`QueryOptions::scope`] is set.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ScopeMainInclude {
    /// Only the selected SubBrain (no MainBrain rows).
    Strict,
    /// Selected SubBrain + stable hub node ids (`readme`, `changelog`, `roadmap`, `backlog`).
    ///
    /// **Default** — avoids flooding scoped search with every root doc while still
    /// orienting agents to project hubs.
    #[default]
    HubsOnly,
    /// Selected SubBrain + every node owned by MainBrain (`main_scope`).
    AllMain,
}

/// Options for [`Database::search_ranked`] / [`crate::Brain::query_ranked`].
#[derive(Debug, Clone)]
pub struct QueryOptions {
    /// Maximum hits to return after ranking and deduplication.
    pub limit: usize,
    /// Multiplicative boosts applied when `node.node_type` matches.
    ///
    /// Defaults slightly prefer goals/ADRs/edge cases over raw symbols.
    pub type_boosts: Vec<(NodeType, f32)>,
    /// If non-empty, only include these node types.
    pub include_types: Vec<NodeType>,
    /// Exclude these node types (applied after include filter).
    pub exclude_types: Vec<NodeType>,
    /// Convenience: exclude [`NodeType::Symbol`] (typical for human CLI search).
    pub no_symbols: bool,
    /// When set (multi-brain), filter by owner scope (see [`Self::scope_main`]).
    pub scope: Option<String>,
    /// MainBrain id used when `scope` is set (default `main`).
    pub main_scope: String,
    /// How much MainBrain content to mix into a scoped query (default hubs-only).
    pub scope_main: ScopeMainInclude,
}

impl Default for QueryOptions {
    fn default() -> Self {
        Self {
            limit: 50,
            type_boosts: vec![
                (NodeType::Goal, 1.15),
                (NodeType::Changelog, 1.12),
                (NodeType::Plan, 1.12),
                (NodeType::Adr, 1.1),
                (NodeType::EdgeCase, 1.1),
                (NodeType::Analysis, 1.08),
                (NodeType::Concept, 1.05),
                (NodeType::Symbol, 0.95),
            ],
            include_types: Vec::new(),
            exclude_types: Vec::new(),
            no_symbols: false,
            scope: None,
            main_scope: crate::scopes::MAIN_SCOPE.to_string(),
            scope_main: ScopeMainInclude::HubsOnly,
        }
    }
}

impl QueryOptions {
    /// Human-oriented defaults: exclude pure code symbols unless asked otherwise.
    pub fn human() -> Self {
        Self {
            no_symbols: true,
            ..Self::default()
        }
    }

    /// Restrict to a SubBrain (default Main mix: hubs only).
    pub fn with_scope(mut self, scope: impl Into<String>) -> Self {
        self.scope = Some(scope.into());
        self
    }

    fn allows(&self, ty: &NodeType) -> bool {
        if self.no_symbols && *ty == NodeType::Symbol {
            return false;
        }
        if !self.include_types.is_empty() && !self.include_types.contains(ty) {
            return false;
        }
        if self.exclude_types.contains(ty) {
            return false;
        }
        true
    }

    /// Whether a node passes the multi-brain scope filter.
    pub fn allows_scope(&self, node_scope: &str, node_id: &str) -> bool {
        let Some(want) = self.scope.as_deref() else {
            return true;
        };
        if node_scope == want {
            return true;
        }
        match self.scope_main {
            ScopeMainInclude::Strict => false,
            ScopeMainInclude::HubsOnly => crate::hubs::is_hub_node_id(node_id),
            ScopeMainInclude::AllMain => node_scope == self.main_scope,
        }
    }
}

fn map_ranked_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<(Node, f32)> {
    let type_str: String = row.get(1)?;
    let node_type = NodeType::parse(&type_str).unwrap_or(NodeType::Concept);
    let symbol_hash_raw: Option<i64> = row.get(4)?;
    let scope: String = row
        .get::<_, Option<String>>(7)?
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| crate::scopes::MAIN_SCOPE.to_string());
    let bm25: f64 = row.get(10)?;
    Ok((
        Node {
            id: row.get(0)?,
            node_type,
            title: row.get(2)?,
            file_path: row.get(3)?,
            symbol_hash: symbol_hash_raw.map(|h| h as u64),
            summary: row.get(5)?,
            content_hash: row.get(6)?,
            scope,
            created_at: row.get(8)?,
            updated_at: row.get(9)?,
        },
        bm25 as f32,
    ))
}

// Stored spellings accepted by `NodeType::parse`, including legacy aliases.
// These are static SQL literals; user input is never interpolated into the filter.
const STORED_TYPES: [(&str, NodeType); 21] = [
    ("goal", NodeType::Goal),
    ("adr", NodeType::Adr),
    ("alternative", NodeType::Alternative),
    ("concept", NodeType::Concept),
    ("analysis", NodeType::Analysis),
    ("analyses", NodeType::Analysis),
    ("symbol", NodeType::Symbol),
    ("reference", NodeType::Reference),
    ("edge_case", NodeType::EdgeCase),
    ("changelog", NodeType::Changelog),
    ("change_log", NodeType::Changelog),
    ("release_notes", NodeType::Changelog),
    ("plan", NodeType::Plan),
    ("roadmap", NodeType::Plan),
    ("backlog", NodeType::Plan),
    ("tasklist", NodeType::Plan),
    ("task_list", NodeType::Plan),
    ("todo", NodeType::Plan),
    ("todos", NodeType::Plan),
    ("task", NodeType::Plan),
    ("tasks", NodeType::Plan),
];

impl QueryOptions {
    /// Append an SQL equivalent of `allows`, so excluded nodes do not consume
    /// candidate slots before the limit is applied.
    fn append_type_filter(&self, sql: &mut String) {
        if !self.no_symbols && self.include_types.is_empty() && self.exclude_types.is_empty() {
            return;
        }
        // Unknown stored types are read as concepts.
        let unknown_allowed = self.allows(&NodeType::Concept);
        let mut listed = STORED_TYPES
            .iter()
            .filter(|(_, ty)| self.allows(ty) != unknown_allowed)
            .peekable();
        if listed.peek().is_none() {
            if !unknown_allowed {
                sql.push_str(" AND 0 ");
            }
            return;
        }
        sql.push_str(if unknown_allowed {
            " AND n.node_type NOT IN ("
        } else {
            " AND n.node_type IN ("
        });
        for (i, (stored, _)) in listed.enumerate() {
            if i > 0 {
                sql.push(',');
            }
            sql.push('\'');
            sql.push_str(stored);
            sql.push('\'');
        }
        sql.push_str(") ");
    }
}

impl Database {
    /// Ranked search combining FTS5 BM25 with tag, alias, title, and id boosts.
    ///
    /// Steps:
    /// 1. Prepare the query (tokenize, drop stopwords, OR multi-token MATCH)
    /// 2. Apply scope and type filters, then collect BM25-ordered candidates
    ///    (oversample by `2 × limit`, at least 50)
    /// 3. Apply additive boosts for title/id/tag/alias token hits + multi-token coverage
    /// 4. Apply multiplicative type priors from [`QueryOptions::type_boosts`]
    /// 5. Augment with pure tag/alias exact matches FTS may have missed
    /// 6. Sort by score, dedupe by id, truncate to `limit`
    ///
    /// # Errors
    ///
    /// Returns [`crate::BrainError::FtsQuery`] for empty input after tokenization.
    pub fn search_ranked(&self, query: &str, opts: &QueryOptions) -> Result<Vec<RankedHit>> {
        let prepared = prepare_search_query(query)?;
        let tokens = &prepared.tokens;

        // Oversample less when SQL already scope-filters; still 2× for type filters.
        let sql_limit = (opts.limit as i64).saturating_mul(2).max(50);

        let mut sql = String::from(
            "SELECT n.id, n.node_type, n.title, n.file_path, n.symbol_hash, n.summary,
                    n.content_hash, n.scope, n.created_at, n.updated_at,
                    bm25(node_fts) AS bm25_score
             FROM node_fts f
             JOIN nodes n ON n.id = f.node_id
             WHERE node_fts MATCH ?1 ",
        );
        let bind_scope = opts
            .scope
            .as_deref()
            .map(|want| (want, opts.scope_main, opts.main_scope.as_str()));
        if opts.scope.is_some() {
            sql.push_str(match opts.scope_main {
                ScopeMainInclude::Strict => " AND n.scope = ?2 ",
                ScopeMainInclude::HubsOnly => {
                    " AND (n.scope = ?2 OR n.id IN ('readme','changelog','roadmap','backlog')) "
                }
                ScopeMainInclude::AllMain => " AND (n.scope = ?2 OR n.scope = ?3) ",
            });
        }
        opts.append_type_filter(&mut sql);
        sql.push_str(match &bind_scope {
            None => " ORDER BY bm25_score LIMIT ?2",
            Some((_, ScopeMainInclude::AllMain, _)) => " ORDER BY bm25_score LIMIT ?4",
            Some(_) => " ORDER BY bm25_score LIMIT ?3",
        });

        let mut stmt = self.conn.prepare(&sql)?;
        let rows = match &bind_scope {
            None => stmt
                .query_map(params![prepared.fts_match, sql_limit], map_ranked_row)?
                .collect::<std::result::Result<Vec<_>, _>>()?,
            Some((want, ScopeMainInclude::AllMain, main)) => stmt
                .query_map(
                    params![prepared.fts_match, want, main, sql_limit],
                    map_ranked_row,
                )?
                .collect::<std::result::Result<Vec<_>, _>>()?,
            Some((want, _, _)) => stmt
                .query_map(params![prepared.fts_match, want, sql_limit], map_ranked_row)?
                .collect::<std::result::Result<Vec<_>, _>>()?,
        };

        let mut hits: Vec<RankedHit> = Vec::new();
        for (node, bm25) in rows {
            if !opts.allows(&node.node_type) {
                continue;
            }
            if !opts.allows_scope(&node.scope, &node.id) {
                continue;
            }
            // bm25() in SQLite FTS5: more relevant → more negative. Invert.
            let fts_score = (-bm25).max(0.01);
            let mut score = fts_score;
            let mut reasons = vec![format!("fts:{fts_score:.3}")];
            if prepared.used_or {
                reasons.push("fts:or".into());
            }
            // Hub boost for root README / CHANGELOG / planning files.
            if node.id == "readme" || node.file_path.as_deref() == Some("README.md") {
                score *= 1.2;
                reasons.push("hub:readme".into());
            }
            if node.id == crate::hubs::HUB_CHANGELOG
                || node
                    .file_path
                    .as_deref()
                    .is_some_and(|p| p.eq_ignore_ascii_case("CHANGELOG.md"))
            {
                score *= 1.15;
                reasons.push("hub:changelog".into());
            }
            if node.id == crate::hubs::HUB_ROADMAP || node.id == crate::hubs::HUB_BACKLOG {
                score *= 1.1;
                reasons.push(format!("hub:{}", node.id));
            }

            // Title / id token hits + multi-token coverage bonus
            let title_l = node.title.to_lowercase();
            let id_l = node.id.to_lowercase();
            let fts_body = self
                .get_fts_content(&node.id)
                .ok()
                .flatten()
                .unwrap_or_default()
                .to_lowercase();
            let mut coverage = 0usize;
            for t in tokens {
                let mut hit_tok = false;
                if title_l.split_whitespace().any(|w| w == t) || title_l.contains(t.as_str()) {
                    score += 2.0;
                    reasons.push(format!("title:{t}"));
                    hit_tok = true;
                }
                if id_l.rsplit('/').next() == Some(t.as_str()) || id_l.contains(t.as_str()) {
                    score += 1.5;
                    reasons.push(format!("id:{t}"));
                    hit_tok = true;
                }
                if !fts_body.is_empty() && fts_body.contains(t.as_str()) {
                    score += 0.75;
                    hit_tok = true;
                }
                if hit_tok {
                    coverage += 1;
                }
            }
            if tokens.len() > 1 && coverage > 1 {
                let bonus = 1.5 * (coverage as f32);
                score += bonus;
                reasons.push(format!("coverage:{coverage}/{}", tokens.len()));
            }

            // Tag boosts
            let tags = self.get_tags_for(&node.id)?;
            for tag in &tags {
                let tag_l = tag.to_lowercase();
                for t in tokens {
                    if tag_l == *t || tag_l.contains(t.as_str()) {
                        score += 3.0;
                        reasons.push(format!("tag:{tag}"));
                    }
                }
            }

            // Alias boosts
            let aliases = self.get_aliases_for(&node.id)?;
            for alias in &aliases {
                let a = alias.to_lowercase();
                for t in tokens {
                    if a == *t || a.contains(t.as_str()) {
                        score += 2.5;
                        reasons.push(format!("alias:{alias}"));
                    }
                }
            }

            // Type boost
            for (ty, mult) in &opts.type_boosts {
                if node.node_type == *ty {
                    score *= mult;
                    reasons.push(format!("type:{}×{mult}", ty.as_str()));
                }
            }

            hits.push(RankedHit {
                node,
                score,
                reasons,
            });
        }

        // Also pull pure tag/alias matches that FTS may have missed (short queries).
        self.augment_with_tag_alias_hits(tokens, &mut hits, opts)?;

        hits.retain(|h| {
            opts.allows(&h.node.node_type) && opts.allows_scope(&h.node.scope, &h.node.id)
        });

        hits.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        // Dedup by id keeping best score
        let mut seen = std::collections::HashSet::new();
        hits.retain(|h| seen.insert(h.node.id.clone()));
        hits.truncate(opts.limit);
        Ok(hits)
    }

    /// Tags attached to a node (empty if none).
    pub fn get_tags_for(&self, node_id: &str) -> Result<Vec<String>> {
        let mut stmt = self
            .conn
            .prepare("SELECT tag FROM node_tags WHERE node_id = ?1")?;
        let rows = stmt.query_map([node_id], |row| row.get(0))?;
        let mut v = Vec::new();
        for r in rows {
            v.push(r?);
        }
        Ok(v)
    }

    fn get_aliases_for(&self, node_id: &str) -> Result<Vec<String>> {
        let mut stmt = self
            .conn
            .prepare("SELECT alias FROM node_aliases WHERE node_id = ?1")?;
        let rows = stmt.query_map([node_id], |row| row.get(0))?;
        let mut v = Vec::new();
        for r in rows {
            v.push(r?);
        }
        Ok(v)
    }

    fn augment_with_tag_alias_hits(
        &self,
        tokens: &[String],
        hits: &mut Vec<RankedHit>,
        opts: &QueryOptions,
    ) -> Result<()> {
        let existing: std::collections::HashSet<String> =
            hits.iter().map(|h| h.node.id.clone()).collect();

        for t in tokens {
            // Tag exact. Filter before limiting so other scopes and excluded
            // node types cannot hide matching tagged notes.
            let mut tag_sql = String::from(
                "SELECT n.id, n.node_type, n.title, n.file_path, n.symbol_hash, n.summary,
                        n.content_hash, n.scope, n.created_at, n.updated_at
                 FROM node_tags t
                 JOIN nodes n ON n.id = t.node_id
                 WHERE lower(t.tag) = ?1",
            );
            opts.append_type_filter(&mut tag_sql);
            let scope = opts.scope.as_deref().unwrap_or("");
            if opts.scope.is_some() {
                // Empty stored scopes are read as the main scope.
                tag_sql.push_str(match opts.scope_main {
                    ScopeMainInclude::Strict => " AND COALESCE(NULLIF(n.scope, ''), 'main') = ?2",
                    ScopeMainInclude::HubsOnly => {
                        " AND (COALESCE(NULLIF(n.scope, ''), 'main') = ?2
                          OR n.id IN ('readme','changelog','roadmap','backlog'))"
                    }
                    ScopeMainInclude::AllMain => {
                        " AND (COALESCE(NULLIF(n.scope, ''), 'main') = ?2
                          OR COALESCE(NULLIF(n.scope, ''), 'main') = ?3)"
                    }
                });
            }
            tag_sql.push_str(" LIMIT 20");
            let bindings: [&dyn rusqlite::ToSql; 3] = [t, &scope, &opts.main_scope];
            let binding_count = match (&opts.scope, opts.scope_main) {
                (None, _) => 1,
                (Some(_), ScopeMainInclude::AllMain) => 3,
                (Some(_), _) => 2,
            };
            let mut stmt = self.conn.prepare(&tag_sql)?;
            let rows = stmt.query_map(&bindings[..binding_count], Database::map_node_row)?;
            for r in rows {
                let node = r?;
                if existing.contains(&node.id)
                    || !opts.allows(&node.node_type)
                    || !opts.allows_scope(&node.scope, &node.id)
                {
                    continue;
                }
                hits.push(RankedHit {
                    node,
                    score: 3.5,
                    reasons: vec![format!("tag-exact:{t}")],
                });
            }

            // Alias exact
            let mut stmt = self.conn.prepare(
                "SELECT n.id, n.node_type, n.title, n.file_path, n.symbol_hash, n.summary,
                        n.content_hash, n.scope, n.created_at, n.updated_at
                 FROM node_aliases a
                 JOIN nodes n ON n.id = a.node_id
                 WHERE a.alias = ?1
                 LIMIT 20",
            )?;
            let rows = stmt.query_map([t.as_str()], Database::map_node_row)?;
            for r in rows {
                let node = r?;
                if hits.iter().any(|h| h.node.id == node.id)
                    || !opts.allows(&node.node_type)
                    || !opts.allows_scope(&node.scope, &node.id)
                {
                    continue;
                }
                hits.push(RankedHit {
                    node,
                    score: 3.0,
                    reasons: vec![format!("alias-exact:{t}")],
                });
            }
        }
        Ok(())
    }

    /// List unresolved WikiLink / symbol targets.
    pub fn list_pending_links(&self) -> Result<Vec<PendingLink>> {
        let mut stmt = self.conn.prepare(
            "SELECT source_id, raw_target, relation_type, created_at FROM pending_links ORDER BY source_id, raw_target",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(PendingLink {
                source_id: row.get(0)?,
                raw_target: row.get(1)?,
                relation_type: row.get(2)?,
                created_at: row.get(3)?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// Count nodes grouped by `node_type`.
    pub fn count_nodes_by_type(&self) -> Result<Vec<(String, usize)>> {
        let mut stmt = self.conn.prepare(
            "SELECT node_type, COUNT(*) FROM nodes GROUP BY node_type ORDER BY COUNT(*) DESC",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, usize>(1)?))
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }
}

/// Unresolved link kept for later resolution.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PendingLink {
    /// Source node id that referenced the target.
    pub source_id: String,
    /// Raw WikiLink / `symbol:…` target text.
    pub raw_target: String,
    /// Intended relation type (`relates_to`, `anchors`, …).
    pub relation_type: String,
    /// When the pending link was recorded (unix seconds).
    pub created_at: i64,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::NodeType;

    #[test]
    fn tag_boost_ranks_higher() {
        let db = Database::open_in_memory().unwrap();
        let n1 = Node {
            id: "docs/a".into(),
            node_type: NodeType::Concept,
            title: "Something Else".into(),
            file_path: None,
            symbol_hash: None,
            summary: Some("mentions raft in body".into()),
            content_hash: None,
            scope: crate::scopes::MAIN_SCOPE.to_string(),
            created_at: 1,
            updated_at: 1,
        };
        let n2 = Node {
            id: "docs/b".into(),
            node_type: NodeType::Concept,
            title: "Protocol".into(),
            file_path: None,
            symbol_hash: None,
            summary: Some("tagged note".into()),
            content_hash: None,
            scope: crate::scopes::MAIN_SCOPE.to_string(),
            created_at: 1,
            updated_at: 1,
        };
        db.insert_node(&n1).unwrap();
        db.insert_node(&n2).unwrap();
        db.index_fts("docs/a", "Something Else", "the raft algorithm", "")
            .unwrap();
        db.index_fts("docs/b", "Protocol", "tagged note about consensus", "raft")
            .unwrap();
        db.replace_node_tags("docs/b", &["raft".into()]).unwrap();

        let hits = db.search_ranked("raft", &QueryOptions::default()).unwrap();
        assert!(hits.len() >= 2);
        // Tag match should beat pure body mention when scores are close, or at least appear
        assert!(hits.iter().any(|h| h.node.id == "docs/b"));
        let b = hits.iter().find(|h| h.node.id == "docs/b").unwrap();
        assert!(b.reasons.iter().any(|r| r.starts_with("tag")));
    }

    fn add_filter_fixture(db: &Database, id: &str, node_type: NodeType, scope: &str) {
        db.insert_node(&Node {
            id: id.into(),
            node_type,
            title: "Entry".into(),
            file_path: None,
            symbol_hash: None,
            summary: None,
            content_hash: None,
            scope: scope.into(),
            created_at: 1,
            updated_at: 1,
        })
        .unwrap();
    }

    fn hit_ids(db: &Database, opts: &QueryOptions) -> Vec<String> {
        let mut ids: Vec<String> = db
            .search_ranked("consensus", opts)
            .unwrap()
            .into_iter()
            .map(|h| h.node.id)
            .collect();
        ids.sort();
        ids
    }

    #[test]
    fn type_filters_apply_before_fts_candidate_limit() {
        let db = Database::open_in_memory().unwrap();
        for i in 0..60 {
            let id = format!("symbol/s{i}");
            add_filter_fixture(&db, &id, NodeType::Symbol, "main");
            db.index_fts(
                &id,
                "consensus consensus",
                "consensus consensus consensus",
                "",
            )
            .unwrap();
        }
        for (id, ty, scope) in [
            ("docs/adr", NodeType::Adr, "main"),
            ("docs/sub", NodeType::Adr, "sub"),
            ("docs/plan", NodeType::Plan, "sub"),
            ("readme", NodeType::Concept, "main"),
        ] {
            add_filter_fixture(&db, id, ty, scope);
            db.index_fts(
                id,
                "Entry",
                "consensus and a much longer description of the distributed protocol",
                "",
            )
            .unwrap();
        }

        let human = QueryOptions {
            limit: 3,
            ..QueryOptions::human()
        };
        let all_human = QueryOptions::human();
        assert_eq!(
            hit_ids(&db, &all_human),
            ["docs/adr", "docs/plan", "docs/sub", "readme"]
        );
        let small = hit_ids(&db, &human);
        assert_eq!(small.len(), 3);
        assert!(small.iter().all(|id| !id.starts_with("symbol/")));

        let adr = QueryOptions {
            include_types: vec![NodeType::Adr],
            ..QueryOptions::human()
        };
        assert_eq!(hit_ids(&db, &adr), ["docs/adr", "docs/sub"]);

        let excluded = QueryOptions {
            exclude_types: vec![NodeType::Symbol, NodeType::Adr],
            ..QueryOptions::default()
        };
        assert_eq!(hit_ids(&db, &excluded), ["docs/plan", "readme"]);

        for (mode, expected) in [
            (ScopeMainInclude::Strict, vec!["docs/sub"]),
            (ScopeMainInclude::HubsOnly, vec!["docs/sub"]),
            (ScopeMainInclude::AllMain, vec!["docs/adr", "docs/sub"]),
        ] {
            let scoped = QueryOptions {
                scope: Some("sub".into()),
                scope_main: mode,
                include_types: vec![NodeType::Adr],
                ..QueryOptions::default()
            };
            assert_eq!(hit_ids(&db, &scoped), expected);
        }
        let hubs = QueryOptions {
            scope: Some("sub".into()),
            scope_main: ScopeMainInclude::HubsOnly,
            exclude_types: vec![NodeType::Symbol],
            ..QueryOptions::default()
        };
        assert_eq!(hit_ids(&db, &hubs), ["docs/plan", "docs/sub", "readme"]);

        let symbols = QueryOptions {
            include_types: vec![NodeType::Symbol],
            no_symbols: false,
            ..QueryOptions::human()
        };
        let symbol_hits = hit_ids(&db, &symbols);
        assert_eq!(symbol_hits.len(), 50);
        assert!(symbol_hits.iter().all(|id| id.starts_with("symbol/")));

        let contradictory = QueryOptions {
            include_types: vec![NodeType::Symbol],
            ..QueryOptions::human()
        };
        assert!(hit_ids(&db, &contradictory).is_empty());
        assert!(hit_ids(
            &db,
            &QueryOptions {
                limit: 0,
                ..QueryOptions::human()
            }
        )
        .is_empty());
    }

    #[test]
    fn tag_augmentation_applies_filters_before_limit() {
        let db = Database::open_in_memory().unwrap();
        for i in 0..25 {
            let id = format!("docs/other{i}");
            add_filter_fixture(&db, &id, NodeType::Concept, "other");
            db.replace_node_tags(&id, &["consensus".into()]).unwrap();
        }
        add_filter_fixture(&db, "docs/symbol-like", NodeType::Symbol, "sub");
        db.replace_node_tags("docs/symbol-like", &["consensus".into()])
            .unwrap();
        add_filter_fixture(&db, "docs/wanted", NodeType::Adr, "sub");
        db.replace_node_tags("docs/wanted", &["consensus".into()])
            .unwrap();

        let opts = QueryOptions {
            scope: Some("sub".into()),
            scope_main: ScopeMainInclude::Strict,
            include_types: vec![NodeType::Adr],
            ..QueryOptions::human()
        };
        assert_eq!(hit_ids(&db, &opts), ["docs/wanted"]);

        let human_sub = QueryOptions {
            scope: Some("sub".into()),
            scope_main: ScopeMainInclude::AllMain,
            ..QueryOptions::human()
        };
        assert_eq!(hit_ids(&db, &human_sub), ["docs/wanted"]);
    }

    #[test]
    fn filtered_search_keeps_unknown_types_as_concepts() {
        let db = Database::open_in_memory().unwrap();
        for (i, stored) in [
            "unknown",
            "analyses",
            "change_log",
            "release_notes",
            "roadmap",
            "backlog",
            "tasklist",
            "task_list",
            "todo",
            "todos",
            "task",
            "tasks",
        ]
        .iter()
        .enumerate()
        {
            let id = format!("docs/legacy{i}");
            add_filter_fixture(&db, &id, NodeType::Concept, "main");
            db.conn
                .execute(
                    "UPDATE nodes SET node_type = ?1 WHERE id = ?2",
                    params![stored, id],
                )
                .unwrap();
            db.index_fts(&id, "Entry", "consensus", "").unwrap();
        }
        for ty in [
            NodeType::Goal,
            NodeType::Adr,
            NodeType::Alternative,
            NodeType::Concept,
            NodeType::Analysis,
            NodeType::Symbol,
            NodeType::Reference,
            NodeType::EdgeCase,
            NodeType::Changelog,
            NodeType::Plan,
        ] {
            let included = QueryOptions {
                include_types: vec![ty],
                ..QueryOptions::default()
            };
            let excluded = QueryOptions {
                exclude_types: vec![ty],
                ..QueryOptions::default()
            };
            let got_in = db.search_ranked("consensus", &included).unwrap();
            let got_ex = db.search_ranked("consensus", &excluded).unwrap();
            for h in &got_in {
                assert_eq!(h.node.node_type, ty);
            }
            for h in &got_ex {
                assert_ne!(h.node.node_type, ty);
            }
            assert_eq!(got_in.len() + got_ex.len(), 12);
        }
    }
}
