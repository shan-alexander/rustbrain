//! Workspace walker: Markdown notes, optional Canvas, optional Rust AST.
//!
//! [`WorkspaceIndexer`] is the engine behind [`crate::Brain::sync`]. It owns a
//! [`Database`], walks the workspace (skipping `target/`, `.git/`, etc.), and:
//!
//! 1. Upserts Markdown nodes transactionally (FTS + tags + aliases + edges)
//! 2. Indexes Obsidian Canvas relationships when the `obsidian` feature is on
//! 3. Extracts Rust symbols when the `ast` feature is on
//! 4. Removes nodes whose source file or symbol no longer exists
//! 5. Resolves pending WikiLink / `symbol:` targets
//! 6. Compiles `.brain/graph.mmap` when the `mmap` feature is on

use crate::error::{BrainError, Result};
#[cfg(feature = "obsidian")]
use crate::id::resolve_link_target;
use crate::id::{
    content_hash, node_id_from_rel_path, rel_path_from_workspace, strip_byte_order_mark,
};
use crate::ignore::IgnoreSet;
use crate::storage::Database;
use crate::types::{Edge, Node, NodeType, SyncStats};
use chrono::Utc;
use std::collections::{BTreeSet, HashSet};
use std::path::{Path, PathBuf};

#[path = "alias_restore.rs"]
mod alias_restore;

/// Indexes a workspace directory into a [`Database`].
pub struct WorkspaceIndexer {
    db: Database,
    workspace: PathBuf,
    ignore: IgnoreSet,
    /// Scope assignment (MainBrain / SubBrain).
    scopes: crate::scopes::WorkspaceManifest,
}

/// What one full walk found on disk, used to detect nodes left behind.
#[derive(Default)]
struct WalkLog {
    /// Ids of every node backed by a file or symbol seen this run.
    live_ids: HashSet<String>,
    /// Workspace-relative paths that exist but could not be indexed.
    failed_paths: HashSet<String>,
    /// Canvas files, re-read after a removal so their edges can move.
    #[cfg(feature = "obsidian")]
    canvas_paths: Vec<PathBuf>,
    /// Where nodes and search rows did not match before the walk.
    gaps: SearchGaps,
    /// Unchanged nodes seen during the walk whose scope alignment is batched once.
    unchanged_scopes: Vec<(String, String)>,
}

/// Nodes and search rows that exist without the other. Both are normally empty.
#[derive(Default)]
struct SearchGaps {
    /// Nodes that carry a content hash but have no search row.
    unsearchable: HashSet<String>,
    /// Search rows whose node does not exist.
    orphaned: HashSet<String>,
}

impl SearchGaps {
    fn read(db: &Database) -> Result<Self> {
        Ok(Self {
            unsearchable: db.nodes_without_search_row()?,
            orphaned: db.search_rows_without_node()?,
        })
    }
}

/// When to match a note's links against the other notes.
#[derive(Clone, Copy)]
enum LinkTiming {
    /// Match every link now, against the nodes that exist so far.
    Now,
    /// Match only exact ids and aliases now and leave the rest pending. Partial
    /// paths and symbol refs have to be compared with every node, so a walk
    /// matches them once at the end, when all nodes exist.
    AfterWalk,
}

impl WorkspaceIndexer {
    /// Create an indexer for `workspace` writing into `db`.
    ///
    /// Loads `.rustbrainignore` (if present) plus built-in skips. When the env
    /// var `RUSTBRAIN_IMPORT_GITIGNORE=1` is set, also merges root `.gitignore`.
    pub fn new(db: Database, workspace: impl Into<PathBuf>) -> Self {
        let workspace = workspace.into();
        let import_gi = std::env::var_os("RUSTBRAIN_IMPORT_GITIGNORE")
            .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
            .unwrap_or(false);
        // Also auto-import gitignore when .rustbrainignore asks for it.
        let import_gi = import_gi || rustbrainignore_requests_gitignore(&workspace);
        let ignore = IgnoreSet::load(&workspace, import_gi).unwrap_or_default();
        let scopes = crate::scopes::load_manifest(&workspace)
            .unwrap_or_else(|_| crate::scopes::WorkspaceManifest::single(&workspace));
        Self {
            db,
            workspace,
            ignore,
            scopes,
        }
    }

    fn owner_scope(&self, rel_str: &str) -> String {
        self.scopes.resolve_scope(rel_str)
    }

    /// Borrow the database.
    pub fn database(&self) -> &Database {
        &self.db
    }

    /// Consume the indexer and return the database.
    pub fn into_database(self) -> Database {
        self.db
    }

    /// Index all supported files under the workspace and bake the mmap cache.
    ///
    /// Nodes indexed by an earlier run are removed when their file was deleted,
    /// renamed or newly ignored, or when their Rust symbol is gone. Links that
    /// pointed at them are resolved again. An alias that a removed node had taken
    /// over from another node goes back to a surviving node that still declares
    /// it (the one with the smallest id if there are several). Links that match
    /// nothing become pending.
    /// Nodes that came from a bundle import are kept, as are nodes of files that
    /// exist but failed to index.
    pub fn index_workspace(&self) -> Result<SyncStats> {
        let mut stats = SyncStats::default();

        #[cfg(feature = "ast")]
        let mut ast_parser =
            crate::ast::CodeAstParser::new_rust().map_err(|e| BrainError::Ast(e.to_string()))?;

        let mut log = WalkLog {
            gaps: SearchGaps::read(&self.db)?,
            ..WalkLog::default()
        };
        self.walk_and_index(
            &self.workspace,
            &mut stats,
            &mut log,
            #[cfg(feature = "ast")]
            &mut ast_parser,
        )?;

        self.db
            .align_node_scopes_batch(&log.unchanged_scopes, self.scopes.is_multi())?;

        self.prune_missing(
            &log,
            &mut stats,
            #[cfg(feature = "ast")]
            &mut ast_parser,
        )?;

        // Phase 2: resolve any pending WikiLinks now that all nodes exist.
        let (resolved, still) = self.db.resolve_pending_links()?;
        stats.edges_created += resolved;
        stats.edges_pending = still;

        // Bake CSR mmap if feature enabled and .brain dir exists.
        let brain_dir = self.workspace.join(".brain");
        if brain_dir.exists() {
            #[cfg(feature = "mmap")]
            {
                let mmap_path = brain_dir.join("graph.mmap");
                self.compile_mmap(&mmap_path)?;
                stats.mmap_written = true;
            }
        }

        if let Ok(counts) = crate::scopes::count_nodes_by_scope(&self.db) {
            stats.by_scope = counts;
        }

        Ok(stats)
    }

    /// Remove nodes the walk no longer found, then relink whatever pointed at them.
    fn prune_missing(
        &self,
        log: &WalkLog,
        stats: &mut SyncStats,
        #[cfg(feature = "ast")] ast_parser: &mut crate::ast::CodeAstParser,
    ) -> Result<()> {
        // A missing root means nothing was walked, not that every note is gone.
        if !self.workspace.is_dir() {
            return Ok(());
        }
        let missing: Vec<String> = self
            .db
            .list_file_backed_nodes()?
            .into_iter()
            .filter(|(id, path)| {
                is_walked_kind(path)
                    && !log.live_ids.contains(id)
                    && !log.failed_paths.contains(path)
            })
            .map(|(id, _)| id)
            .collect();
        if missing.is_empty() {
            return Ok(());
        }

        let pruned = self.db.prune_indexed_nodes(&missing, |conn, released| {
            self.restore_released_aliases(conn, released, log, stats)
        })?;
        if pruned.removed == 0 {
            return Ok(());
        }
        eprintln!(
            "rustbrain: removed {} node(s) whose source is gone",
            pruned.removed
        );

        // The deleted edges did not keep the author's link text, so read it again
        // from the files that held the links. These passes are not new work for
        // the caller's stats; pending counts are refreshed by the resolve phase.
        let mut scratch = SyncStats::default();
        let sources: BTreeSet<&String> = pruned
            .link_sources
            .iter()
            .filter(|(id, _)| log.live_ids.contains(id))
            .map(|(_, path)| path)
            .collect();
        for rel in sources {
            let path = self.workspace.join(rel);
            match path.extension().and_then(|e| e.to_str()) {
                Some("md") => self
                    .index_markdown_node(
                        &path,
                        &log.gaps,
                        LinkTiming::AfterWalk,
                        None,
                        &mut scratch,
                    )
                    .map(|_| ()),
                #[cfg(feature = "ast")]
                Some("rs") => self
                    .index_rust_file(&path, ast_parser, &log.gaps, None, &mut scratch)
                    .map(|_| ()),
                _ => Ok(()),
            }
            .unwrap_or_else(|e| report_skip(&path, &e, stats));
        }
        #[cfg(feature = "obsidian")]
        for path in &log.canvas_paths {
            self.index_canvas_file(path, &mut scratch)
                .unwrap_or_else(|e| report_skip(path, &e, stats));
        }
        Ok(())
    }

    /// Bake current database into zero-copy CSR mmap (atomic replace).
    pub fn compile_mmap(&self, output_path: &Path) -> Result<()> {
        #[cfg(feature = "mmap")]
        {
            let node_ids = self.db.get_all_node_ids()?;
            let edges = self.db.get_csr_edges()?;
            // Phase A: no embeddings yet — vector_dim = 0.
            crate::mmap::CsrCompiler::compile(output_path, &node_ids, &edges, None, 0)?;
            Ok(())
        }
        #[cfg(not(feature = "mmap"))]
        {
            let _ = output_path;
            Err(BrainError::FeatureDisabled("mmap"))
        }
    }

    /// Index a single Markdown note (transactional, content-hash aware).
    pub fn index_markdown_file(&self, file_path: &Path, stats: &mut SyncStats) -> Result<()> {
        let gaps = SearchGaps::read(&self.db)?;
        self.index_markdown_node(file_path, &gaps, LinkTiming::Now, None, stats)
            .map(|_| ())
    }

    /// Index one note and return its node id (None when the file is not indexable).
    ///
    /// A note is skipped when its hash matches, unless it is unsearchable:
    /// a bundle import stores the hash without any text to search.
    fn index_markdown_node(
        &self,
        file_path: &Path,
        gaps: &SearchGaps,
        timing: LinkTiming,
        scope_queue: Option<&mut Vec<(String, String)>>,
        stats: &mut SyncStats,
    ) -> Result<Option<String>> {
        if !file_path.exists() || file_path.extension().and_then(|e| e.to_str()) != Some("md") {
            return Ok(None);
        }

        let raw_bytes = std::fs::read(file_path)?;
        // Hashed without the mark too, so notes indexed with it are read again once.
        let hash = content_hash(
            raw_bytes
                .strip_prefix(b"\xEF\xBB\xBF")
                .unwrap_or(&raw_bytes),
        );
        let content = String::from_utf8_lossy(&raw_bytes);
        let content = strip_byte_order_mark(&content);

        let rel = rel_path_from_workspace(&self.workspace, file_path);
        let rel_str = rel.to_string_lossy().replace('\\', "/");
        if self.ignore.is_ignored(&rel_str, false) {
            return Ok(None);
        }

        let hub = crate::hubs::detect_project_hub(&rel);
        let node_id = hub
            .map(|h| h.node_id().to_string())
            .unwrap_or_else(|| node_id_from_rel_path(&rel));

        #[cfg_attr(not(feature = "obsidian"), allow(unused_mut))]
        let mut scope = self.owner_scope(&rel_str);
        // Frontmatter `scope:` may override path ownership when multi-brain and id is known.
        if self.scopes.is_multi() {
            #[cfg(feature = "obsidian")]
            {
                let (fm_early, _) = crate::obsidian::parse_frontmatter(content);
                if let Some(fm) = fm_early.as_ref() {
                    if let Some(s) = fm
                        .extra
                        .get("scope")
                        .and_then(|v| v.as_str())
                        .map(|s| s.trim().to_ascii_lowercase().replace('_', "-"))
                        .filter(|s| !s.is_empty())
                    {
                        if s == self.scopes.main_id
                            || self.scopes.find_scope(&s).is_some()
                            || s == crate::scopes::MAIN_SCOPE
                        {
                            scope = if s == crate::scopes::MAIN_SCOPE {
                                self.scopes.main_id.clone()
                            } else {
                                self.scopes
                                    .find_scope(&s)
                                    .map(|sc| sc.id.clone())
                                    .unwrap_or(s)
                            };
                        }
                    }
                }
            }
        }
        if let Some(existing) = self.db.get_content_hash(&node_id)? {
            if existing == hash && !gaps.unsearchable.contains(&node_id) {
                // Keep scope aligned when multi-brain roots change without content edits.
                if let Some(queue) = scope_queue {
                    queue.push((node_id.clone(), scope));
                } else {
                    self.db
                        .align_node_scope(&node_id, &scope, self.scopes.is_multi())?;
                }
                stats.nodes_skipped_unchanged += 1;
                return Ok(Some(node_id));
            }
        }

        #[cfg(feature = "obsidian")]
        let (frontmatter, body) = crate::obsidian::parse_frontmatter(content);
        #[cfg(not(feature = "obsidian"))]
        let body: &str = content;

        let title = resolve_title(
            #[cfg(feature = "obsidian")]
            frontmatter.as_ref(),
            #[cfg(not(feature = "obsidian"))]
            None,
            body,
            &rel,
        );

        let node_type = {
            #[cfg(feature = "obsidian")]
            {
                let parsed = frontmatter
                    .as_ref()
                    .and_then(|fm| fm.node_type.as_deref())
                    .and_then(NodeType::parse);
                match hub {
                    // Root README is the project front door; default to Goal unless author overrides.
                    Some(crate::hubs::ProjectHub::Readme) => parsed.unwrap_or(NodeType::Goal),
                    // Keep a Changelog → first-class Changelog type.
                    Some(crate::hubs::ProjectHub::Changelog) => {
                        parsed.unwrap_or(NodeType::Changelog)
                    }
                    // ROADMAP / BACKLOG → Plan (roadmaps, tasklists, todos).
                    Some(crate::hubs::ProjectHub::Roadmap | crate::hubs::ProjectHub::Backlog) => {
                        parsed.unwrap_or(NodeType::Plan)
                    }
                    None => parsed.unwrap_or(NodeType::Concept),
                }
            }
            #[cfg(not(feature = "obsidian"))]
            {
                match hub {
                    Some(crate::hubs::ProjectHub::Readme) => NodeType::Goal,
                    Some(crate::hubs::ProjectHub::Changelog) => NodeType::Changelog,
                    Some(crate::hubs::ProjectHub::Roadmap | crate::hubs::ProjectHub::Backlog) => {
                        NodeType::Plan
                    }
                    None => NodeType::Concept,
                }
            }
        };

        let now = Utc::now().timestamp();
        let base_summary = if hub == Some(crate::hubs::ProjectHub::Changelog) {
            crate::hubs::changelog_latest_heading(body)
                .unwrap_or_else(|| first_substantive_line(body))
        } else {
            first_substantive_line(body)
        };

        let mut tags: Vec<String> = {
            #[cfg(feature = "obsidian")]
            {
                frontmatter
                    .as_ref()
                    .map(|fm| fm.tags.clone())
                    .unwrap_or_default()
            }
            #[cfg(not(feature = "obsidian"))]
            {
                Vec::new()
            }
        };

        let aliases: Vec<String> = {
            #[cfg(feature = "obsidian")]
            {
                frontmatter
                    .as_ref()
                    .map(|fm| fm.aliases.clone())
                    .unwrap_or_default()
            }
            #[cfg(not(feature = "obsidian"))]
            {
                Vec::new()
            }
        };

        // Optional frontmatter status/state (plan lifecycle).
        let fm_status: Option<String> = {
            #[cfg(feature = "obsidian")]
            {
                frontmatter.as_ref().and_then(|fm| {
                    fm.extra
                        .get("status")
                        .or_else(|| fm.extra.get("state"))
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string())
                })
            }
            #[cfg(not(feature = "obsidian"))]
            {
                None
            }
        };

        // Plan densification: status tokens for FTS + compact summary (optional; no-op if no signal).
        let (fts_body, summary) = if node_type == NodeType::Plan
            || hub == Some(crate::hubs::ProjectHub::Roadmap)
            || hub == Some(crate::hubs::ProjectHub::Backlog)
        {
            crate::plan_status::enrich_plan_index_fields(body, fm_status.as_deref(), &base_summary)
        } else {
            (body.to_string(), base_summary)
        };

        // Collect wikilinks before the transaction writes.
        #[cfg(feature = "obsidian")]
        let wikilinks = crate::obsidian::extract_wikilinks(body);

        // Architecture plan: symbol:crate::module::Name anchors in notes.
        let symbol_refs = crate::symbols::extract_symbol_refs(body);

        let node = Node {
            id: node_id.clone(),
            node_type,
            title: title.clone(),
            file_path: Some(rel_str.clone()),
            symbol_hash: None,
            summary: Some(summary),
            content_hash: Some(hash),
            scope: scope.clone(),
            created_at: now,
            updated_at: now,
        };

        // Densify scope token for FTS when multi-brain is on.
        if self.scopes.is_multi() {
            let token = format!("scope:{scope}");
            if !tags.iter().any(|t| t == &token) {
                tags.push(token);
            }
        }
        let tags_str = tags.join(" ");
        let mut links_for_tx: Vec<(String, String)> = {
            #[cfg(feature = "obsidian")]
            {
                wikilinks
                    .iter()
                    .map(|l| {
                        // WikiLinks of form [[symbol:…]] become anchors, not relates_to.
                        if let Some(rest) = l.target_node.strip_prefix("symbol:") {
                            (format!("symbol:{rest}"), "anchors".to_string())
                        } else {
                            (l.target_node.clone(), "relates_to".to_string())
                        }
                    })
                    .collect()
            }
            #[cfg(not(feature = "obsidian"))]
            {
                Vec::new()
            }
        };
        for sref in &symbol_refs {
            links_for_tx.push((format!("symbol:{}", sref.raw), "anchors".to_string()));
        }

        // Also register file stem and title as aliases for link resolution.
        let mut extra_aliases = aliases.clone();
        alias_restore::append_markdown_aliases(
            &mut extra_aliases,
            &self.workspace,
            &node,
            hub,
            body,
            fm_status.as_deref(),
        );

        self.db.with_transaction(|conn| {
            let is_new = self.db.insert_node_on(conn, &node)?;
            self.db.replace_node_tags_on(conn, &node_id, &tags)?;
            self.db
                .replace_node_aliases_on(conn, &node_id, &extra_aliases)?;
            let may_exist = !is_new || gaps.orphaned.contains(&node_id);
            self.db
                .index_fts_on(conn, &node_id, &title, &fts_body, &tags_str, may_exist)?;

            // Clear prior outbound edges + pending for this source (idempotent).
            self.db.clear_edges_from_on(conn, &node_id, "relates_to")?;
            self.db.clear_edges_from_on(conn, &node_id, "anchors")?;
            self.db.clear_pending_links_for_on(conn, &node_id)?;

            for (raw_target, rel_type) in &links_for_tx {
                let resolved = match (raw_target.strip_prefix("symbol:"), timing) {
                    (Some(_), LinkTiming::AfterWalk) => None,
                    (Some(sym_path), LinkTiming::Now) => {
                        resolve_symbol_against_conn(conn, sym_path)?
                    }
                    (None, LinkTiming::AfterWalk) => {
                        resolve_exact_against_conn(conn, &raw_target.trim().to_lowercase())?
                    }
                    (None, LinkTiming::Now) => resolve_against_conn(conn, raw_target)?,
                };

                if let Some(target_id) = resolved {
                    let edge = Edge {
                        source_id: node_id.clone(),
                        target_id,
                        relation_type: rel_type.clone(),
                        weight: 1.0,
                        decay_rate: 0.0,
                        created_at: now,
                    };
                    self.db.insert_edge_on(conn, &edge)?;
                    stats.edges_created += 1;
                } else {
                    self.db
                        .insert_pending_link_on(conn, &node_id, raw_target, rel_type, now)?;
                    stats.edges_pending += 1;
                }
            }
            Ok(())
        })?;

        stats.markdown_files += 1;
        stats.nodes_upserted += 1;
        Ok(Some(node_id))
    }

    /// Index an Obsidian Canvas (`.canvas`) file into graph edges.
    ///
    /// Resolves file/text node labels to existing note ids when possible;
    /// otherwise records pending links. Requires the `obsidian` feature.
    #[cfg(feature = "obsidian")]
    pub fn index_canvas_file(&self, file_path: &Path, stats: &mut SyncStats) -> Result<()> {
        if !file_path.exists() || file_path.extension().and_then(|e| e.to_str()) != Some("canvas") {
            return Ok(());
        }

        let content = std::fs::read_to_string(file_path)?;
        let canvas = crate::obsidian::ObsidianCanvas::parse_str(&content)
            .map_err(|e| BrainError::indexer(e.to_string()))?;
        let now = Utc::now().timestamp();
        let relationships = canvas.extract_relationships();

        let (ids, aliases, titles) = self.db.link_resolution_maps()?;

        self.db.with_transaction(|conn| {
            for (src_raw, dst_raw, rel) in &relationships {
                let src = resolve_link_target(src_raw, &ids, &aliases, &titles);
                let dst = resolve_link_target(dst_raw, &ids, &aliases, &titles);
                match (src, dst) {
                    (Some(s), Some(d)) => {
                        let edge = Edge {
                            source_id: s,
                            target_id: d,
                            relation_type: rel.clone(),
                            weight: 1.0,
                            decay_rate: 0.0,
                            created_at: now,
                        };
                        self.db.insert_edge_on(conn, &edge)?;
                        stats.edges_created += 1;
                    }
                    (Some(s), None) => {
                        self.db
                            .insert_pending_link_on(conn, &s, dst_raw, rel, now)?;
                        stats.edges_pending += 1;
                    }
                    _ => {
                        // Source unknown — skip with pending if we can map nothing.
                        stats.edges_pending += 1;
                    }
                }
            }
            Ok(())
        })?;

        stats.canvas_files += 1;
        Ok(())
    }

    fn walk_and_index(
        &self,
        dir: &Path,
        stats: &mut SyncStats,
        log: &mut WalkLog,
        #[cfg(feature = "ast")] ast_parser: &mut crate::ast::CodeAstParser,
    ) -> Result<()> {
        if !dir.exists() {
            return Ok(());
        }

        let entries = std::fs::read_dir(dir)?;
        for entry in entries {
            let entry = entry?;
            let path = entry.path();

            if path.is_dir() {
                if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                    if self.ignore.skip_dir_name(name) {
                        continue;
                    }
                }
                let rel = rel_path_from_workspace(&self.workspace, &path);
                let rel_str = rel.to_string_lossy().replace('\\', "/");
                if self.ignore.is_ignored(&rel_str, true) {
                    continue;
                }
                self.walk_and_index(
                    &path,
                    stats,
                    log,
                    #[cfg(feature = "ast")]
                    ast_parser,
                )?;
            } else {
                let rel = rel_path_from_workspace(&self.workspace, &path);
                let rel_str = rel.to_string_lossy().replace('\\', "/");
                if self.ignore.is_ignored(&rel_str, false) {
                    continue;
                }
                let ext = path.extension().and_then(|e| e.to_str());
                let result = match ext {
                    Some("md") => self
                        .index_markdown_node(
                            &path,
                            &log.gaps,
                            LinkTiming::AfterWalk,
                            Some(&mut log.unchanged_scopes),
                            stats,
                        )
                        .map(|id| log.live_ids.extend(id)),
                    #[cfg(feature = "obsidian")]
                    Some("canvas") => self
                        .index_canvas_file(&path, stats)
                        .map(|()| log.canvas_paths.push(path.clone())),
                    #[cfg(feature = "ast")]
                    Some("rs") => self
                        .index_rust_file(
                            &path,
                            ast_parser,
                            &log.gaps,
                            Some(&mut log.unchanged_scopes),
                            stats,
                        )
                        .map(|ids| log.live_ids.extend(ids)),
                    _ => Ok(()),
                };
                if let Err(e) = result {
                    // Never abort a full-workspace sync for one bad file.
                    report_skip(&path, &e, stats);
                    log.failed_paths.insert(rel_str);
                }
            }
        }
        Ok(())
    }

    /// Index one Rust file and return the ids of its symbol nodes.
    #[cfg(feature = "ast")]
    fn index_rust_file(
        &self,
        path: &Path,
        ast_parser: &mut crate::ast::CodeAstParser,
        gaps: &SearchGaps,
        mut scope_queue: Option<&mut Vec<(String, String)>>,
        stats: &mut SyncStats,
    ) -> Result<Vec<String>> {
        let rel = rel_path_from_workspace(&self.workspace, path);
        let rel_str = rel.to_string_lossy().replace('\\', "/");
        if self.ignore.is_ignored(&rel_str, false) {
            return Ok(Vec::new());
        }
        let crate_name = infer_crate_name(&self.workspace, path);
        let source = std::fs::read_to_string(path)?;
        let anchors = ast_parser
            .parse_symbols(&crate_name, &rel_str, &source)
            .map_err(|e| BrainError::Ast(e.to_string()))?;

        let mut ids = Vec::with_capacity(anchors.len());
        for anchor in &anchors {
            self.db.insert_symbol_anchor(anchor)?;

            let node_id = crate::symbols::symbol_node_id(
                &anchor.crate_name,
                &anchor.module_path,
                &anchor.symbol_name,
            );
            // Include doc comments in the hash so WikiLink edits in /// re-index.
            let sig = format!(
                "{}::{}::{}@{}-{}#{}",
                anchor.crate_name,
                anchor.module_path,
                anchor.symbol_name,
                anchor.start_line,
                anchor.end_line,
                anchor.doc_comment.as_deref().unwrap_or("")
            );
            let chash = crate::id::content_hash(sig.as_bytes());
            let unchanged = self
                .db
                .get_content_hash(&node_id)?
                .is_some_and(|existing| existing == chash)
                && !gaps.unsearchable.contains(&node_id);

            let scope = self.owner_scope(&anchor.file_path);
            if unchanged {
                if let Some(queue) = scope_queue.as_deref_mut() {
                    queue.push((node_id.clone(), scope));
                } else {
                    self.db
                        .align_node_scope(&node_id, &scope, self.scopes.is_multi())?;
                }
                stats.nodes_skipped_unchanged += 1;
            } else {
                let now = Utc::now().timestamp();
                let node = Node {
                    id: node_id.clone(),
                    node_type: NodeType::Symbol,
                    title: anchor.symbol_name.clone(),
                    file_path: Some(anchor.file_path.clone()),
                    symbol_hash: Some(anchor.symbol_hash),
                    summary: anchor.doc_comment.clone(),
                    content_hash: Some(chash),
                    scope: scope.clone(),
                    created_at: now,
                    updated_at: now,
                };

                // Aliases for resolution: bare name, Type::method, full path.
                let aliases = alias_restore::symbol_aliases(
                    &anchor.crate_name,
                    &anchor.module_path,
                    &anchor.symbol_name,
                );

                let fts_body = format!(
                    "{} {} {} {}",
                    anchor.symbol_name,
                    anchor.module_path,
                    anchor.crate_name,
                    anchor.doc_comment.as_deref().unwrap_or("")
                );
                let (tags, fts_tags) = if self.scopes.is_multi() {
                    let token = format!("scope:{scope}");
                    let fts_tags = format!("symbol {token}");
                    (vec![token], fts_tags)
                } else {
                    (Vec::new(), "symbol".to_string())
                };

                self.db.with_transaction(|conn| {
                    let is_new = self.db.insert_node_on(conn, &node)?;
                    self.db.replace_node_aliases_on(conn, &node_id, &aliases)?;
                    self.db.replace_node_tags_on(conn, &node_id, &tags)?;
                    let may_exist = !is_new || gaps.orphaned.contains(&node_id);
                    self.db.index_fts_on(
                        conn,
                        &node_id,
                        &node.title,
                        &fts_body,
                        &fts_tags,
                        may_exist,
                    )
                })?;

                stats.nodes_upserted += 1;
            }

            // Always (re)link rustdoc WikiLinks → notes so new notes resolve later.
            self.link_symbol_doc_wikis(&node_id, anchor.doc_comment.as_deref(), stats)?;

            stats.symbol_anchors += 1;
            ids.push(node_id);
        }
        stats.rust_files += 1;
        Ok(ids)
    }

    /// Parse `[[WikiLinks]]` in rustdoc (`///` / `//!` / `/**`) and edge symbol → note.
    ///
    /// Relation type: `doc_links` (code documents/references a brain node).
    /// Exact ids and aliases are linked here. Other targets become pending links,
    /// which the end of the walk resolves (see [`LinkTiming::AfterWalk`]).
    #[cfg(feature = "ast")]
    fn link_symbol_doc_wikis(
        &self,
        symbol_node_id: &str,
        doc_comment: Option<&str>,
        stats: &mut SyncStats,
    ) -> Result<()> {
        #[cfg(not(feature = "obsidian"))]
        let _ = &stats;
        let doc_plain = doc_comment.map(strip_rustdoc_prefixes).unwrap_or_default();

        self.db.with_transaction(|conn| {
            self.db
                .clear_edges_from_on(conn, symbol_node_id, "doc_links")?;
            // Drop only pending rows for this symbol that were doc_links (full clear is ok:
            // symbols do not use other pending kinds).
            self.db.clear_pending_links_for_on(conn, symbol_node_id)?;

            if doc_plain.trim().is_empty() {
                return Ok(());
            }

            // WikiLink extraction lives under the `obsidian` feature (default on).
            #[cfg(feature = "obsidian")]
            {
                let now = Utc::now().timestamp();
                let wikis = crate::obsidian::extract_wikilinks(&doc_plain);
                for w in wikis {
                    let target = w.target_node.trim();
                    if target.is_empty() {
                        continue;
                    }
                    // Skip pure symbol: refs in docs — notes own note→code anchors.
                    if target.starts_with("symbol:") {
                        continue;
                    }
                    let resolved = resolve_exact_against_conn(conn, &target.to_lowercase())?;
                    if let Some(target_id) = resolved {
                        if target_id == symbol_node_id {
                            continue;
                        }
                        let edge = Edge {
                            source_id: symbol_node_id.to_string(),
                            target_id,
                            relation_type: "doc_links".into(),
                            weight: 1.0,
                            decay_rate: 0.0,
                            created_at: now,
                        };
                        self.db.insert_edge_on(conn, &edge)?;
                        stats.edges_created += 1;
                    } else {
                        self.db.insert_pending_link_on(
                            conn,
                            symbol_node_id,
                            &format!("[[{target}]]"),
                            "doc_links",
                            now,
                        )?;
                        stats.edges_pending += 1;
                    }
                }
            }
            Ok(())
        })
    }
}

/// Normalize `///` / `//!` / block-doc lines into plain text for WikiLink extraction.
#[cfg(feature = "ast")]
fn strip_rustdoc_prefixes(doc: &str) -> String {
    let mut out = String::new();
    for line in doc.lines() {
        let t = line.trim();
        let body = if let Some(rest) = t.strip_prefix("///") {
            rest.strip_prefix(' ').unwrap_or(rest)
        } else if let Some(rest) = t.strip_prefix("//!") {
            rest.strip_prefix(' ').unwrap_or(rest)
        } else if t.starts_with("/**") || t.starts_with("*/") {
            continue;
        } else if let Some(rest) = t.strip_prefix('*') {
            rest.strip_prefix(' ').unwrap_or(rest)
        } else {
            t
        };
        out.push_str(body);
        out.push('\n');
    }
    out
}

/// Count and print a file that could not be indexed; the sync carries on.
fn report_skip(path: &Path, err: &BrainError, stats: &mut SyncStats) {
    stats.file_errors += 1;
    eprintln!("rustbrain: skip {} ({err})", path.display());
}

/// True when this build indexes the file type, so a node missing from the walk is stale.
///
/// Without the `ast` feature `.rs` files are never visited and their nodes must stay.
fn is_walked_kind(rel_path: &str) -> bool {
    let ext = Path::new(rel_path).extension().and_then(|e| e.to_str());
    ext == Some("md") || (cfg!(feature = "ast") && ext == Some("rs"))
}

fn rustbrainignore_requests_gitignore(workspace: &Path) -> bool {
    let path = workspace.join(".rustbrainignore");
    let Ok(text) = std::fs::read_to_string(path) else {
        return false;
    };
    text.lines().any(|l| {
        let t = l.trim().to_ascii_lowercase();
        t == "# rustbrain: import-gitignore"
            || t == "#!import-gitignore"
            || t.contains("rustbrain: import-gitignore")
    })
}

fn first_substantive_line(body: &str) -> String {
    for line in body.lines() {
        let t = line.trim();
        if t.is_empty() {
            continue;
        }
        // Skip pure heading markers only lines handled below
        let cleaned = t.trim_start_matches('#').trim();
        if !cleaned.is_empty() {
            return cleaned.to_string();
        }
    }
    String::new()
}

fn resolve_title(
    #[cfg(feature = "obsidian")] frontmatter: Option<&crate::obsidian::Frontmatter>,
    #[cfg(not(feature = "obsidian"))] frontmatter: Option<&()>,
    body: &str,
    rel: &Path,
) -> String {
    #[cfg(feature = "obsidian")]
    if let Some(fm) = frontmatter {
        if let Some(title) = fm.extra.get("title").and_then(|v| v.as_str()) {
            let t = title.trim();
            if !t.is_empty() {
                return t.to_string();
            }
        }
    }
    #[cfg(not(feature = "obsidian"))]
    let _ = frontmatter;

    // First H1
    for line in body.lines() {
        let t = line.trim();
        if let Some(rest) = t.strip_prefix("# ") {
            let t = rest.trim();
            if !t.is_empty() {
                return t.to_string();
            }
        }
    }

    rel.file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("Untitled")
        .to_string()
}

#[cfg(feature = "ast")]
fn infer_crate_name(workspace: &Path, file: &Path) -> String {
    // Walk up looking for Cargo.toml
    let mut cur = file.parent();
    while let Some(dir) = cur {
        let cargo = dir.join("Cargo.toml");
        if cargo.exists() {
            if let Ok(text) = std::fs::read_to_string(&cargo) {
                if let Some(name) = parse_cargo_package_name(&text) {
                    return name;
                }
            }
            if let Some(n) = dir.file_name().and_then(|n| n.to_str()) {
                return n.to_string();
            }
        }
        if dir == workspace {
            break;
        }
        cur = dir.parent();
    }
    workspace
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("workspace")
        .to_string()
}

#[cfg(feature = "ast")]
fn parse_cargo_package_name(toml: &str) -> Option<String> {
    let mut in_package = false;
    for line in toml.lines() {
        let t = line.trim();
        if t.starts_with('[') {
            in_package = t == "[package]";
            continue;
        }
        if in_package {
            if let Some(rest) = t.strip_prefix("name") {
                let rest = rest.trim().trim_start_matches('=').trim();
                let name = rest.trim_matches('"').trim_matches('\'').to_string();
                if !name.is_empty() {
                    return Some(name);
                }
            }
        }
    }
    None
}

/// Resolve `symbol:…` path against symbol nodes / aliases.
fn resolve_symbol_against_conn(
    conn: &rusqlite::Connection,
    raw_path: &str,
) -> Result<Option<String>> {
    // Collect all symbol node ids (type=symbol).
    let mut stmt = conn.prepare("SELECT id FROM nodes WHERE node_type = 'symbol'")?;
    let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
    let mut ids = std::collections::HashSet::new();
    for r in rows {
        ids.insert(r?);
    }

    let mut fallback: Result<Option<String>> = Ok(None);
    let resolved = crate::symbols::resolve_symbol_link(raw_path, &ids, |name| {
        match resolve_against_conn(conn, name) {
            Ok(v) => v,
            Err(e) => {
                fallback = Err(e);
                None
            }
        }
    });
    fallback?;
    Ok(resolved)
}

/// Match a trimmed, lowercase link target that is a full node id or an alias.
///
/// Both lookups use an index, so the cost does not grow with the workspace.
fn resolve_exact_against_conn(conn: &rusqlite::Connection, key: &str) -> Result<Option<String>> {
    // Exact id
    let exact: Option<String> = conn
        .query_row("SELECT id FROM nodes WHERE id = ?1", [key], |row| {
            row.get(0)
        })
        .optional_compat()?;
    if exact.is_some() {
        return Ok(exact);
    }

    // Alias
    conn.query_row(
        "SELECT node_id FROM node_aliases WHERE alias = ?1",
        [key],
        |row| row.get(0),
    )
    .optional_compat()
}

/// Resolve a link target using the live connection (aliases + ids + titles).
///
/// Reads every node when the target is neither an id nor an alias.
fn resolve_against_conn(conn: &rusqlite::Connection, raw: &str) -> Result<Option<String>> {
    let key = raw.trim().to_lowercase();
    if key.is_empty() {
        return Ok(None);
    }

    let exact = resolve_exact_against_conn(conn, &key)?;
    if exact.is_some() {
        return Ok(exact);
    }

    // Title (case-insensitive) — may be ambiguous; take if unique
    let mut stmt = conn.prepare("SELECT id FROM nodes WHERE lower(title) = ?1")?;
    let rows = stmt.query_map([&key], |row| row.get::<_, String>(0))?;
    let mut hits = Vec::new();
    for r in rows {
        hits.push(r?);
    }
    if hits.len() == 1 {
        return Ok(Some(hits.remove(0)));
    }

    // Unique suffix match
    let mut stmt = conn.prepare("SELECT id FROM nodes")?;
    let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
    let mut suffix_hits = Vec::new();
    for r in rows {
        let id = r?;
        if id == key
            || id.ends_with(&format!("/{key}"))
            || id.rsplit('/').next() == Some(key.as_str())
        {
            suffix_hits.push(id);
        }
    }
    suffix_hits.sort();
    suffix_hits.dedup();
    if suffix_hits.len() == 1 {
        return Ok(Some(suffix_hits.remove(0)));
    }

    Ok(None)
}

/// Local trait shim so we can call `.optional()` style without importing OptionalExtension in every use.
trait OptionalCompat<T> {
    fn optional_compat(self) -> Result<Option<T>>;
}

impl<T> OptionalCompat<T> for std::result::Result<T, rusqlite::Error> {
    fn optional_compat(self) -> Result<Option<T>> {
        match self {
            Ok(v) => Ok(Some(v)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(BrainError::from(e)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[cfg(feature = "obsidian")]
    #[test]
    fn index_workspace_and_fts_idempotent() {
        let dir = tempdir().unwrap();
        let docs = dir.path().join("docs");
        std::fs::create_dir_all(&docs).unwrap();
        std::fs::write(
            docs.join("raft.md"),
            "---\ntags: [raft]\nnode_type: concept\naliases: [Raft Consensus]\n---\n# Raft Consensus\nRelates to [[log-compaction]].\n",
        )
        .unwrap();
        std::fs::write(
            docs.join("log-compaction.md"),
            "---\ntags: [log]\nnode_type: concept\n---\n# Log Compaction\nSee [[raft]].\n",
        )
        .unwrap();

        let brain = dir.path().join(".brain");
        std::fs::create_dir_all(&brain).unwrap();
        let db = Database::open(brain.join("db.sqlite")).unwrap();
        let indexer = WorkspaceIndexer::new(db, dir.path());

        let s1 = indexer.index_workspace().unwrap();
        assert_eq!(s1.markdown_files, 2);
        assert!(s1.edges_created >= 2);
        let fts1 = indexer.database().count_fts_rows().unwrap();
        assert_eq!(fts1, 2);

        // Second sync should skip unchanged content and keep FTS row count stable.
        // Touch is not done — content hash matches → nodes_skipped.
        let s2 = indexer.index_workspace().unwrap();
        assert_eq!(s2.nodes_skipped_unchanged, 2);
        assert_eq!(indexer.database().count_fts_rows().unwrap(), 2);

        // Force reindex by changing content
        std::fs::write(
            docs.join("raft.md"),
            "---\ntags: [raft]\nnode_type: concept\n---\n# Raft Consensus\nUpdated body [[log-compaction]].\n",
        )
        .unwrap();
        let s3 = indexer.index_workspace().unwrap();
        assert_eq!(s3.nodes_upserted, 1);
        assert_eq!(indexer.database().count_fts_rows().unwrap(), 2);

        let hits = indexer.database().search_fts("raft").unwrap();
        assert!(!hits.is_empty());
        assert!(hits.iter().any(|n| n.id.contains("raft")));
    }

    #[cfg(feature = "ast")]
    #[test]
    fn strip_rustdoc_prefixes_keeps_wikilink() {
        let raw = "/// Primary engine. See [[use-sqlite]].\n/// Second line.";
        let plain = strip_rustdoc_prefixes(raw);
        assert!(plain.contains("[[use-sqlite]]"));
        assert!(!plain.contains("///"));
    }

    #[cfg(all(feature = "ast", feature = "obsidian"))]
    #[test]
    fn rustdoc_wikilink_creates_doc_links_edge() {
        let dir = tempdir().unwrap();
        let docs = dir.path().join("docs/adr");
        let src = dir.path().join("src");
        std::fs::create_dir_all(&docs).unwrap();
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(
            dir.path().join("Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        std::fs::write(
            docs.join("use-sqlite.md"),
            "---\nnode_type: adr\naliases: [use-sqlite]\n---\n# Use SQLite\n\nLocal store.\n",
        )
        .unwrap();
        std::fs::write(
            src.join("lib.rs"),
            r#"/// Primary engine. See [[use-sqlite]] and [[docs/adr/use-sqlite]].
pub struct StorageEngine;

impl StorageEngine {
    /// Open the store.
    pub fn open() {}
}
"#,
        )
        .unwrap();

        let brain = dir.path().join(".brain");
        std::fs::create_dir_all(&brain).unwrap();
        let db = Database::open(brain.join("db.sqlite")).unwrap();
        let indexer = WorkspaceIndexer::new(db, dir.path());
        // Two syncs: notes first pass may race walk order; second resolves pending.
        let _ = indexer.index_workspace().unwrap();
        let s = indexer.index_workspace().unwrap();
        let _ = s;

        let edges = indexer.database().get_all_edges().unwrap();
        let doc_links: Vec<_> = edges
            .iter()
            .filter(|e| e.relation_type == "doc_links")
            .collect();
        assert!(
            !doc_links.is_empty(),
            "expected doc_links from rustdoc WikiLink, edges={edges:?}"
        );
        assert!(doc_links
            .iter()
            .any(|e| e.source_id.contains("StorageEngine")));
        assert!(doc_links
            .iter()
            .any(|e| e.target_id.contains("use-sqlite")
                || e.target_id.contains("docs/adr/use-sqlite")));
    }

    /// An empty `tags:` or a single alias must not cost a note its type, status or aliases.
    #[cfg(feature = "obsidian")]
    #[test]
    fn obsidian_property_shapes_keep_note_metadata() {
        let dir = tempdir().unwrap();
        let docs = dir.path().join("docs");
        std::fs::create_dir_all(&docs).unwrap();
        std::fs::write(
            docs.join("store.md"),
            "---\ntags:\naliases: Storage Decision\nnode_type: adr\n---\n# Use SQLite\n\nLocal.\n",
        )
        .unwrap();
        std::fs::write(
            docs.join("other.md"),
            "# Other\n\nSee [[Storage Decision]].\n",
        )
        .unwrap();

        let brain = dir.path().join(".brain");
        std::fs::create_dir_all(&brain).unwrap();
        let db = Database::open(brain.join("db.sqlite")).unwrap();
        let indexer = WorkspaceIndexer::new(db, dir.path());
        indexer.index_workspace().unwrap();

        let node = indexer.database().get_node("docs/store").unwrap().unwrap();
        assert_eq!(node.node_type, NodeType::Adr);
        assert_eq!(node.summary.as_deref(), Some("Use SQLite"));
        let edges = indexer.database().get_all_edges().unwrap();
        assert!(
            edges
                .iter()
                .any(|e| e.source_id == "docs/other" && e.target_id == "docs/store"),
            "alias link not resolved: {edges:?}"
        );
    }

    /// Without `obsidian`, notes are still indexed and searchable as plain Markdown;
    /// frontmatter types and WikiLinks are not interpreted.
    #[cfg(not(feature = "obsidian"))]
    #[test]
    fn plain_markdown_indexes_without_obsidian() {
        let dir = tempdir().unwrap();
        let docs = dir.path().join("docs");
        std::fs::create_dir_all(&docs).unwrap();
        std::fs::write(
            docs.join("raft.md"),
            "---\nnode_type: adr\n---\n# Raft Consensus\nSee [[log-compaction]].\n",
        )
        .unwrap();
        std::fs::create_dir_all(dir.path().join(".brain")).unwrap();
        let db = Database::open(dir.path().join(".brain/db.sqlite")).unwrap();
        let indexer = WorkspaceIndexer::new(db, dir.path());

        let stats = indexer.index_workspace().unwrap();
        assert_eq!(stats.markdown_files, 1);
        assert_eq!(stats.edges_created, 0);
        assert_eq!(stats.edges_pending, 0);
        let hits = indexer.database().search_fts("consensus").unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].title, "Raft Consensus");
        assert_eq!(hits[0].node_type, NodeType::Concept);
    }

    #[cfg(feature = "obsidian")]
    #[test]
    fn pending_link_then_resolve() {
        let dir = tempdir().unwrap();
        let docs = dir.path().join("docs");
        std::fs::create_dir_all(&docs).unwrap();
        std::fs::write(
            docs.join("a.md"),
            "---\nnode_type: concept\n---\n# A\nLink to [[b]].\n",
        )
        .unwrap();

        let brain = dir.path().join(".brain");
        std::fs::create_dir_all(&brain).unwrap();
        let db = Database::open(brain.join("db.sqlite")).unwrap();
        let indexer = WorkspaceIndexer::new(db, dir.path());
        let s1 = indexer.index_workspace().unwrap();
        assert!(s1.edges_pending >= 1 || indexer.database().count_pending_links().unwrap() >= 1);

        std::fs::write(
            docs.join("b.md"),
            "---\nnode_type: concept\n---\n# B\nBack.\n",
        )
        .unwrap();
        let s2 = indexer.index_workspace().unwrap();
        assert!(s2.edges_created >= 1 || indexer.database().count_edges().unwrap() >= 1);
    }

    #[cfg(feature = "obsidian")]
    #[test]
    fn plan_note_status_densified_in_fts() {
        let dir = tempdir().unwrap();
        let plans = dir.path().join("docs/plans");
        std::fs::create_dir_all(&plans).unwrap();
        std::fs::write(
            plans.join("sprint.md"),
            "---\nnode_type: plan\nstatus: in_progress\n---\n# Sprint\n\n## Backlog\n\n- [ ] Write docs\n\n## Done\n\n- [x] Scaffold hub\n",
        )
        .unwrap();
        let brain = dir.path().join(".brain");
        std::fs::create_dir_all(&brain).unwrap();
        let db = Database::open(brain.join("db.sqlite")).unwrap();
        let indexer = WorkspaceIndexer::new(db, dir.path());
        indexer.index_workspace().unwrap();
        let node = indexer
            .database()
            .get_node("docs/plans/sprint")
            .unwrap()
            .expect("plan node");
        assert_eq!(node.node_type, NodeType::Plan);
        assert!(
            node.summary
                .as_deref()
                .is_some_and(|s| s.contains("status=in_progress") && s.contains("open")),
            "summary={:?}",
            node.summary
        );
        let fts = indexer
            .database()
            .get_fts_content("docs/plans/sprint")
            .unwrap()
            .unwrap_or_default();
        assert!(fts.contains("status:in_progress"), "fts={fts}");
        assert!(
            fts.contains("status:done") || fts.contains("task:done:"),
            "fts={fts}"
        );
        let hits = indexer
            .database()
            .search_ranked("status:in_progress", &crate::query::QueryOptions::human())
            .unwrap();
        assert!(
            hits.iter().any(|h| h.node.id == "docs/plans/sprint"),
            "hits={:?}",
            hits.iter().map(|h| &h.node.id).collect::<Vec<_>>()
        );
    }

    #[test]
    fn root_changelog_indexes_as_stable_hub() {
        let dir = tempdir().unwrap();
        std::fs::write(
            dir.path().join("CHANGELOG.md"),
            "# Changelog\n\n## [0.3.15] - 2026-07-31\n\n### Added\n- changelog hub\n\n## [0.3.14] - 2026-07-30\n\n### Fixed\n- prior\n",
        )
        .unwrap();
        std::fs::write(dir.path().join("README.md"), "# Demo\n\nA crate.\n").unwrap();
        let brain = dir.path().join(".brain");
        std::fs::create_dir_all(&brain).unwrap();
        let db = Database::open(brain.join("db.sqlite")).unwrap();
        let indexer = WorkspaceIndexer::new(db, dir.path());
        indexer.index_workspace().unwrap();

        let node = indexer
            .database()
            .get_node(crate::hubs::HUB_CHANGELOG)
            .unwrap()
            .expect("changelog hub");
        assert_eq!(node.node_type, NodeType::Changelog);
        assert_eq!(node.file_path.as_deref(), Some("CHANGELOG.md"));
        assert!(
            node.summary
                .as_deref()
                .is_some_and(|s| s.contains("0.3.15")),
            "summary={:?}",
            node.summary
        );
        // Version alias for FTS resolution
        let hits = indexer
            .database()
            .search_ranked("0.3.15", &crate::query::QueryOptions::default())
            .unwrap();
        assert!(
            hits.iter().any(|h| h.node.id == crate::hubs::HUB_CHANGELOG),
            "hits={:?}",
            hits.iter().map(|h| &h.node.id).collect::<Vec<_>>()
        );
    }

    /// Windows editors start UTF-8 files with a byte order mark.
    #[test]
    fn byte_order_mark_does_not_change_what_is_indexed() {
        let dir = tempdir().unwrap();
        let bom = |rel: &str, text: &str| write(dir.path(), rel, &format!("\u{feff}{text}"));
        bom(
            "docs/store.md",
            "---\nnode_type: adr\naliases: [Storage Decision]\n---\n# Use SQLite\nLocal.\n",
        );
        // The later "# " line used to become the title.
        bom("docs/setup.md", "# Setup\n\n~~~sh\n# install it\n~~~\n");
        write(
            dir.path(),
            "docs/other.md",
            "# Other\n[[Storage Decision]]\n",
        );
        let ix = indexer_at(dir.path());
        ix.index_workspace().unwrap();

        let db = ix.database();
        let setup = db.get_node("docs/setup").unwrap().unwrap();
        assert_eq!(setup.title, "Setup");
        assert_eq!(setup.summary.as_deref(), Some("Setup"));
        #[cfg(feature = "obsidian")]
        {
            let store = db.get_node("docs/store").unwrap().unwrap();
            assert_eq!(store.node_type, NodeType::Adr);
            assert_eq!(store.summary.as_deref(), Some("Use SQLite"));
            let links = db.get_all_edges().unwrap();
            assert!(links
                .iter()
                .any(|e| e.source_id == "docs/other" && e.target_id == "docs/store"));
        }
    }

    /// A brain synced before the mark was handled holds the hash of the raw bytes.
    #[test]
    fn note_indexed_with_its_byte_order_mark_is_indexed_again() {
        let dir = tempdir().unwrap();
        let text = "\u{feff}# Setup\nSteps.\n";
        write(dir.path(), "docs/setup.md", text);
        let ix = indexer_at(dir.path());
        ix.index_workspace().unwrap();
        ix.database()
            .conn
            .execute(
                "UPDATE nodes SET title = 'setup', content_hash = ?1 WHERE id = 'docs/setup'",
                [content_hash(text.as_bytes())],
            )
            .unwrap();

        ix.index_workspace().unwrap();
        let node = ix.database().get_node("docs/setup").unwrap().unwrap();
        assert_eq!(node.title, "Setup");
        let stats = ix.index_workspace().unwrap();
        assert_eq!(stats.nodes_skipped_unchanged, 1, "{stats:?}");
    }

    fn write(root: &Path, rel: &str, text: &str) {
        let path = root.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    fn indexer_at(root: &Path) -> WorkspaceIndexer {
        let brain = root.join(".brain");
        std::fs::create_dir_all(&brain).unwrap();
        WorkspaceIndexer::new(Database::open(brain.join("db.sqlite")).unwrap(), root)
    }

    #[test]
    fn deleted_note_is_removed_from_every_table() {
        let dir = tempdir().unwrap();
        write(
            dir.path(),
            "docs/raft.md",
            "---\ntags: [quorum]\n---\n# Raft\nElection text.\n",
        );
        write(dir.path(), "docs/other.md", "# Other\nUnrelated.\n");
        let ix = indexer_at(dir.path());
        ix.index_workspace().unwrap();
        assert_eq!(ix.database().search_fts("election").unwrap().len(), 1);

        std::fs::remove_file(dir.path().join("docs/raft.md")).unwrap();
        ix.index_workspace().unwrap();

        let db = ix.database();
        assert!(db.get_node("docs/raft").unwrap().is_none());
        assert!(db.search_fts("election").unwrap().is_empty());
        assert_eq!(db.count_nodes().unwrap(), 1);
        assert_eq!(db.count_fts_rows().unwrap(), 1);
        assert!(db.get_tags_for("docs/raft").unwrap().is_empty());
        assert!(db.get_node("docs/other").unwrap().is_some());
    }

    #[cfg(feature = "obsidian")]
    #[test]
    fn link_to_deleted_note_becomes_pending_and_recovers() {
        let dir = tempdir().unwrap();
        write(
            dir.path(),
            "docs/a.md",
            "# A\nSee [[target-note|the target]].\n",
        );
        write(dir.path(), "docs/target-note.md", "# Target\nBody.\n");
        let ix = indexer_at(dir.path());
        assert_eq!(ix.index_workspace().unwrap().edges_pending, 0);
        assert_eq!(ix.database().count_edges().unwrap(), 1);

        std::fs::remove_file(dir.path().join("docs/target-note.md")).unwrap();
        let stats = ix.index_workspace().unwrap();
        assert_eq!(stats.edges_pending, 1);
        assert_eq!(ix.database().count_edges().unwrap(), 0);

        write(dir.path(), "docs/target-note.md", "# Target\nBack.\n");
        let stats = ix.index_workspace().unwrap();
        assert_eq!(stats.edges_pending, 0);
        assert_eq!(ix.database().count_edges().unwrap(), 1);
    }

    #[cfg(feature = "obsidian")]
    #[test]
    fn links_follow_a_moved_note() {
        let dir = tempdir().unwrap();
        write(dir.path(), "docs/a.md", "# A\nSee [[raft]].\n");
        write(dir.path(), "docs/raft.md", "# Raft\nBody.\n");
        write(
            dir.path(),
            "map.canvas",
            r#"{"nodes":[{"id":"1","type":"file","file":"raft","x":0,"y":0,"width":1,"height":1},{"id":"2","type":"file","file":"docs/a","x":0,"y":0,"width":1,"height":1}],"edges":[{"id":"e","fromNode":"1","toNode":"2","label":"explains"}]}"#,
        );
        let ix = indexer_at(dir.path());
        ix.index_workspace().unwrap();
        ix.index_workspace().unwrap();
        assert_eq!(ix.database().count_edges().unwrap(), 2);

        std::fs::create_dir_all(dir.path().join("docs/consensus")).unwrap();
        std::fs::rename(
            dir.path().join("docs/raft.md"),
            dir.path().join("docs/consensus/raft.md"),
        )
        .unwrap();
        ix.index_workspace().unwrap();

        let mut edges: Vec<(String, String)> = ix
            .database()
            .get_all_edges()
            .unwrap()
            .into_iter()
            .map(|e| (e.source_id, e.target_id))
            .collect();
        edges.sort();
        assert_eq!(
            edges,
            [
                ("docs/a".to_string(), "docs/consensus/raft".to_string()),
                ("docs/consensus/raft".to_string(), "docs/a".to_string()),
            ]
        );
    }

    #[cfg(feature = "obsidian")]
    #[test]
    fn alias_returns_to_another_note_when_its_owner_is_deleted() {
        let dir = tempdir().unwrap();
        let mut stats = SyncStats::default();
        let ix = indexer_at(dir.path());
        write(
            dir.path(),
            "docs/original.md",
            "---\naliases: [Shared Name]\n---\n# Original\nFirst note.\n",
        );
        ix.index_workspace().unwrap();
        write(
            dir.path(),
            "docs/temporary.md",
            "---\naliases: [Shared Name]\n---\n# Temporary\nSecond note.\n",
        );
        ix.index_markdown_file(&dir.path().join("docs/temporary.md"), &mut stats)
            .unwrap();
        write(
            dir.path(),
            "docs/linker.md",
            "# Linker\nSee [[Shared Name]].\n",
        );
        ix.index_workspace().unwrap();

        let db = ix.database();
        let owner = || {
            db.link_resolution_maps()
                .unwrap()
                .1
                .get("shared name")
                .cloned()
        };
        let targets = || {
            db.get_all_edges()
                .unwrap()
                .into_iter()
                .filter(|e| e.source_id == "docs/linker")
                .map(|e| e.target_id)
                .collect::<Vec<_>>()
        };
        assert_eq!(owner().as_deref(), Some("docs/temporary"));
        assert_eq!(targets(), ["docs/temporary"]);

        std::fs::remove_file(dir.path().join("docs/temporary.md")).unwrap();
        let synced = ix.index_workspace().unwrap();
        assert_eq!(owner().as_deref(), Some("docs/original"));
        assert_eq!(targets(), ["docs/original"]);
        assert_eq!(synced.edges_pending, 0);
    }

    #[test]
    fn shared_titles_and_stems_return_in_a_stable_order_after_removal() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        let ix = indexer_at(root);
        let mut stats = SyncStats::default();
        write(root, "b/overview.md", "# Shared Topic\nSecond survivor.\n");
        write(root, "a/overview.md", "# Shared Topic\nFirst survivor.\n");
        write(
            root,
            "a/untouched.md",
            "# Untouched\nKeeps its own names.\n",
        );
        ix.index_workspace().unwrap();

        write(root, "z/overview.md", "# Shared Topic\nTemporary note.\n");
        ix.index_markdown_file(&root.join("z/overview.md"), &mut stats)
            .unwrap();
        let aliases = || ix.database().link_resolution_maps().unwrap().1;
        assert_eq!(aliases()["shared topic"], "z/overview");
        assert_eq!(aliases()["overview"], "z/overview");

        // Ignoring the owner removes it just like deleting it does.
        write(root, ".rustbrainignore", "z/\n");
        let ix = indexer_at(root);
        ix.index_workspace().unwrap();
        let aliases = || ix.database().link_resolution_maps().unwrap().1;
        let restored = aliases();
        assert_eq!(restored["shared topic"], "a/overview");
        assert_eq!(restored["overview"], "a/overview");
        assert_eq!(restored["untouched"], "a/untouched");

        // A note that already took the names before pruning keeps them.
        write(root, "c/overview.md", "# Shared Topic\nNew owner.\n");
        ix.index_workspace().unwrap();
        assert_eq!(aliases()["shared topic"], "c/overview");
        std::fs::rename(root.join("c/overview.md"), root.join("d.md")).unwrap();
        write(root, "d.md", "# Shared Topic\nMoved owner.\n");
        ix.index_workspace().unwrap();
        assert_eq!(aliases()["shared topic"], "d");
        assert_eq!(aliases()["overview"], "a/overview");

        std::fs::remove_file(root.join("a/untouched.md")).unwrap();
        ix.index_workspace().unwrap();
        assert!(!aliases().contains_key("untouched"));
    }

    #[cfg(feature = "obsidian")]
    #[test]
    fn hub_and_plan_aliases_return_after_the_owner_is_deleted() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        let ix = indexer_at(root);
        let mut stats = SyncStats::default();
        write(
            root,
            "CHANGELOG.md",
            "# Changelog\n\n## [1.2.3] - 2026-01-01\nRelease notes body.\n",
        );
        write(
            root,
            "docs/work.md",
            "\u{feff}---\nnode_type: plan\nstatus: blocked\naliases: [Current Work]\n---\n# Work\nPlan body.\n",
        );
        ix.index_workspace().unwrap();
        write(
            root,
            "docs/temporary.md",
            "---\naliases: [keepachangelog, 1.2.3, status:blocked, blocked, Current Work]\n---\n# Temporary\nTakes the names.\n",
        );
        ix.index_markdown_file(&root.join("docs/temporary.md"), &mut stats)
            .unwrap();
        let aliases = || ix.database().link_resolution_maps().unwrap().1;
        let names = [
            ("keepachangelog", "changelog"),
            ("1.2.3", "changelog"),
            ("status:blocked", "docs/work"),
            ("blocked", "docs/work"),
            ("current work", "docs/work"),
        ];
        for (name, _) in names {
            assert_eq!(aliases()[name], "docs/temporary", "{name}");
        }

        std::fs::remove_file(root.join("docs/temporary.md")).unwrap();
        ix.index_workspace().unwrap();
        for (name, expected) in names {
            assert_eq!(
                aliases().get(name).map(String::as_str),
                Some(expected),
                "{name}"
            );
        }
    }

    #[cfg(all(feature = "ast", feature = "obsidian"))]
    #[test]
    fn symbol_aliases_and_note_aliases_return_when_the_other_is_deleted() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        let ix = indexer_at(root);
        let mut stats = SyncStats::default();
        write(
            root,
            "Cargo.toml",
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n",
        );
        write(
            root,
            "src/lib.rs",
            "pub struct Engine;\n\nimpl Engine {\n    pub fn start(&self) {}\n}\n",
        );
        ix.index_workspace().unwrap();
        let aliases = || ix.database().link_resolution_maps().unwrap().1;
        let before = aliases();
        let names: Vec<String> = before
            .iter()
            .filter(|(_, id)| {
                id.starts_with("symbol/") && (id.ends_with("Engine") || id.ends_with("start"))
            })
            .map(|(name, _)| name.clone())
            .collect();
        assert!(names.iter().any(|n| n == "engine"), "{before:?}");
        assert!(names.iter().any(|n| n == "start"), "{before:?}");

        let yaml = serde_json::to_string(&names).unwrap();
        let note = format!("---\naliases: {yaml}\n---\n# Engine notes\nTakes symbol names.\n");
        write(root, "docs/engine-notes.md", &note);
        ix.index_markdown_file(&root.join("docs/engine-notes.md"), &mut stats)
            .unwrap();
        for name in &names {
            assert_eq!(aliases()[name], "docs/engine-notes", "{name}");
        }
        std::fs::remove_file(root.join("docs/engine-notes.md")).unwrap();
        ix.index_workspace().unwrap();
        for name in &names {
            assert_eq!(aliases().get(name), before.get(name), "{name}");
        }

        // The other direction: the code takes the name, then the code is deleted.
        write(root, "docs/engine-notes.md", &note);
        ix.index_workspace().unwrap();
        write(
            root,
            "src/lib.rs",
            "/// Powers the demo.\npub struct Engine;\n\nimpl Engine {\n    pub fn start(&self) {}\n}\n",
        );
        ix.index_workspace().unwrap();
        assert!(aliases()["engine"].starts_with("symbol/"));
        std::fs::remove_file(root.join("src/lib.rs")).unwrap();
        ix.index_workspace().unwrap();
        for name in &names {
            assert_eq!(
                aliases().get(name).map(String::as_str),
                Some("docs/engine-notes"),
                "{name}"
            );
        }
    }

    #[test]
    fn failed_alias_restore_rolls_back_the_removal_and_retries() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        let ix = indexer_at(root);
        let mut stats = SyncStats::default();
        write(root, "docs/original.md", "# Shared Topic\nFirst note.\n");
        ix.index_workspace().unwrap();
        write(root, "docs/temporary.md", "# Shared Topic\nSecond note.\n");
        ix.index_markdown_file(&root.join("docs/temporary.md"), &mut stats)
            .unwrap();
        std::fs::remove_file(root.join("docs/temporary.md")).unwrap();

        let db = ix.database();
        db.conn
            .execute_batch(
                "CREATE TRIGGER fail_alias_restore BEFORE INSERT ON node_aliases
                 BEGIN SELECT RAISE(ABORT, 'cannot restore alias'); END;",
            )
            .unwrap();
        assert!(ix.index_workspace().is_err());
        assert!(db.get_node("docs/temporary").unwrap().is_some());

        db.conn
            .execute_batch("DROP TRIGGER fail_alias_restore;")
            .unwrap();
        ix.index_workspace().unwrap();
        assert!(db.get_node("docs/temporary").unwrap().is_none());
        let aliases = db.link_resolution_maps().unwrap().1;
        assert_eq!(
            aliases.get("shared topic").map(String::as_str),
            Some("docs/original")
        );
    }

    #[test]
    fn newly_ignored_note_is_removed() {
        let dir = tempdir().unwrap();
        write(dir.path(), "private/plan.md", "# Plan\nSecret text.\n");
        indexer_at(dir.path()).index_workspace().unwrap();
        write(dir.path(), ".rustbrainignore", "private/\n");

        let ix = indexer_at(dir.path());
        ix.index_workspace().unwrap();
        assert!(ix.database().search_fts("secret").unwrap().is_empty());
    }

    #[test]
    fn imported_nodes_survive_sync() {
        let dir = tempdir().unwrap();
        write(dir.path(), "docs/local.md", "# Local\nBody.\n");
        let ix = indexer_at(dir.path());
        let db = ix.database();
        // Same rows a bundle import writes: a foreign path and hash, no text to search.
        for id in ["docs/shared", "docs/rescoped"] {
            db.insert_node(&Node {
                id: id.into(),
                node_type: NodeType::Concept,
                title: id.into(),
                file_path: Some(format!("{id}.md")),
                symbol_hash: None,
                summary: None,
                content_hash: Some("foreign".into()),
                scope: crate::scopes::MAIN_SCOPE.to_string(),
                created_at: 1,
                updated_at: 1,
            })
            .unwrap();
        }
        db.set_node_scope("docs/rescoped", "team").unwrap();

        ix.index_workspace().unwrap();
        assert!(ix.database().get_node("docs/shared").unwrap().is_some());
        assert!(ix.database().get_node("docs/rescoped").unwrap().is_some());
    }

    #[cfg(feature = "ast")]
    #[test]
    fn removed_symbol_goes_but_unreadable_file_keeps_its_nodes() {
        let dir = tempdir().unwrap();
        write(
            dir.path(),
            "src/lib.rs",
            "pub fn stays() {}\npub fn goes() {}\n",
        );
        write(dir.path(), "src/bad.rs", "pub fn kept() {}\n");
        let ix = indexer_at(dir.path());
        ix.index_workspace().unwrap();
        assert_eq!(ix.database().count_symbol_anchors().unwrap(), 3);

        write(dir.path(), "src/lib.rs", "pub fn stays() {}\n");
        std::fs::write(dir.path().join("src/bad.rs"), [0xff, 0xfe, 0x00]).unwrap();
        let stats = ix.index_workspace().unwrap();
        assert_eq!(stats.file_errors, 1);

        let mut titles: Vec<String> = ix
            .database()
            .get_all_nodes()
            .unwrap()
            .into_iter()
            .map(|n| n.title)
            .collect();
        titles.sort();
        assert_eq!(titles, ["kept", "stays"]);
        assert_eq!(ix.database().count_symbol_anchors().unwrap(), 2);
    }

    /// Every row a sync may rewrite, in a stable order.
    #[cfg(feature = "ast")]
    fn index_rows(db: &Database) -> Vec<String> {
        let mut rows = Vec::new();
        for sql in [
            "SELECT id || '|' || scope || '|' || updated_at FROM nodes ORDER BY 1",
            "SELECT node_id || '|' || tag FROM node_tags ORDER BY 1",
            "SELECT rowid || '|' || node_id || '|' || content || '|' || tags FROM node_fts ORDER BY 1",
        ] {
            let mut stmt = db.conn.prepare(sql).unwrap();
            let found = stmt.query_map([], |row| row.get::<_, String>(0)).unwrap();
            rows.extend(found.map(|r| r.unwrap()));
        }
        rows
    }

    #[cfg(feature = "ast")]
    fn two_scopes(root: &Path) {
        crate::scopes::enable_multi(root, false).unwrap();
        crate::scopes::add_scope(
            root,
            "alpha",
            &["alpha".to_string()],
            &[],
            crate::scopes::ScopeSource::Manual,
        )
        .unwrap();
    }

    #[cfg(feature = "ast")]
    #[test]
    fn unchanged_sync_rewrites_nothing() {
        for multi in [false, true] {
            let dir = tempdir().unwrap();
            write(dir.path(), "docs/raft.md", "# Raft\nConsensus.\n");
            write(dir.path(), "alpha/docs/log.md", "# Log\nCompaction.\n");
            write(dir.path(), "alpha/src/lib.rs", "pub fn compact() {}\n");
            if multi {
                two_scopes(dir.path());
            }
            let ix = indexer_at(dir.path());
            ix.index_workspace().unwrap();
            let before = index_rows(ix.database());
            assert_eq!(before.iter().any(|r| r.contains("scope:alpha")), multi);

            let stats = ix.index_workspace().unwrap();
            assert_eq!(stats.nodes_upserted, 0);
            assert_eq!(stats.nodes_skipped_unchanged, 3);
            assert_eq!(index_rows(ix.database()), before, "multi={multi}");
        }
    }

    #[test]
    fn a_new_node_replaces_a_search_row_that_had_no_node() {
        let dir = tempdir().unwrap();
        write(dir.path(), "docs/raft.md", "# Raft\nConsensus.\n");
        let ix = indexer_at(dir.path());
        ix.database()
            .index_fts("docs/raft", "Raft", "leftover", "")
            .unwrap();
        ix.index_workspace().unwrap();
        assert_eq!(ix.database().count_fts_rows().unwrap(), 1);
        assert!(ix.database().search_fts("leftover").unwrap().is_empty());
        assert_eq!(ix.database().search_fts("consensus").unwrap().len(), 1);
    }

    #[cfg(feature = "ast")]
    #[test]
    fn nodes_that_share_an_id_keep_one_search_row() {
        let dir = tempdir().unwrap();
        write(
            dir.path(),
            "src/lib.rs",
            "#[cfg(unix)]\npub fn open() {}\n#[cfg(windows)]\npub fn open() {}\n",
        );
        // Both names map to the README hub.
        write(dir.path(), "README.md", "# Upper\nCarrots.\n");
        write(dir.path(), "Readme.md", "# Mixed\nCarrots.\n");
        let ix = indexer_at(dir.path());
        ix.index_workspace().unwrap();
        let db = ix.database();
        assert_eq!(db.count_fts_rows().unwrap(), 2);
        assert_eq!(db.get_all_nodes().unwrap().len(), 2);
    }

    #[test]
    fn resync_does_not_make_unrelated_notes_share_a_tag() {
        let dir = tempdir().unwrap();
        write(dir.path(), "docs/raft.md", "# Raft\nConsensus.\n");
        write(dir.path(), "docs/soup.md", "# Soup\nCarrots.\n");
        let ix = indexer_at(dir.path());
        ix.index_workspace().unwrap();
        // What earlier versions left behind on every unchanged note.
        for id in ["docs/raft", "docs/soup"] {
            ix.database().set_node_scope(id, "main").unwrap();
        }
        ix.index_workspace().unwrap();

        let db = ix.database();
        assert!(db.get_tags_for("docs/raft").unwrap().is_empty());
        assert!(db.search_fts("main").unwrap().is_empty());
        assert_eq!(db.search_fts("carrots").unwrap().len(), 1);
    }

    #[cfg(feature = "ast")]
    #[test]
    fn unchanged_nodes_follow_a_new_scope() {
        let dir = tempdir().unwrap();
        write(
            dir.path(),
            "alpha/docs/log.md",
            "---\ntags: [wal]\n---\n# Log\nCompaction.\n",
        );
        write(dir.path(), "alpha/src/lib.rs", "pub fn compact() {}\n");
        indexer_at(dir.path()).index_workspace().unwrap();
        two_scopes(dir.path());

        let ix = indexer_at(dir.path());
        let stats = ix.index_workspace().unwrap();
        assert_eq!(stats.nodes_skipped_unchanged, 2);
        let db = ix.database();
        assert_eq!(db.search_fts("alpha").unwrap().len(), 2);
        assert_eq!(db.search_fts("wal").unwrap().len(), 1);
        for node in db.get_all_nodes().unwrap() {
            assert_eq!(node.scope, "alpha", "{}", node.id);
            assert!(db
                .get_tags_for(&node.id)
                .unwrap()
                .contains(&"scope:alpha".to_string()));
        }
        // Symbols keep the word that marks them as symbols.
        assert_eq!(db.search_fts("symbol").unwrap().len(), 1);
    }

    #[test]
    fn note_imported_with_a_matching_hash_becomes_searchable() {
        let from = tempdir().unwrap();
        let to = tempdir().unwrap();
        for dir in [&from, &to] {
            write(dir.path(), "docs/raft.md", "# Raft\nQuorum votes.\n");
        }
        let source = indexer_at(from.path());
        source.index_workspace().unwrap();
        let bundle = from.path().join("shared.brainbundle");
        crate::exporter::BrainExporter::export_bundle(source.database(), &bundle, false).unwrap();

        let ix = indexer_at(to.path());
        crate::exporter::BrainImporter::import_bundle(ix.database(), &bundle).unwrap();
        ix.index_workspace().unwrap();
        assert_eq!(ix.database().search_fts("quorum").unwrap().len(), 1);
        let again = ix.index_workspace().unwrap();
        assert_eq!(again.nodes_skipped_unchanged, 1);
    }

    /// (source, target, relation) of every edge, sorted.
    #[cfg(feature = "obsidian")]
    fn links(ix: &WorkspaceIndexer) -> Vec<(String, String, String)> {
        let mut links: Vec<_> = ix
            .database()
            .get_all_edges()
            .unwrap()
            .into_iter()
            .map(|e| (e.source_id, e.target_id, e.relation_type))
            .collect();
        links.sort();
        links
    }

    #[cfg(all(feature = "ast", feature = "obsidian"))]
    #[test]
    fn first_sync_links_rustdoc_to_notes_walked_later() {
        // Each crate documents a note that sits in the other crate, so one of
        // the two is indexed before its note, whatever order the disk lists.
        let dir = tempdir().unwrap();
        for (own, other) in [("alpha", "beta"), ("beta", "alpha")] {
            write(
                dir.path(),
                &format!("{own}/src/lib.rs"),
                &format!("/// See [[{other}-design]].\npub fn {own}_run() {{}}\n"),
            );
            write(
                dir.path(),
                &format!("{own}/docs/{own}-design.md"),
                "# Design\nText.\n",
            );
        }
        let ix = indexer_at(dir.path());
        let stats = ix.index_workspace().unwrap();
        assert_eq!(stats.edges_pending, 0);
        let first = links(&ix);
        assert_eq!(first.len(), 2, "{first:?}");
        assert!(first.iter().all(|(_, _, relation)| relation == "doc_links"));

        ix.index_workspace().unwrap();
        assert_eq!(links(&ix), first);
    }

    #[cfg(feature = "obsidian")]
    #[test]
    fn ambiguous_short_link_stays_pending_in_any_walk_order() {
        // Two notes end in "concepts/raft". The links must not go to whichever
        // of them happened to be indexed first.
        let dir = tempdir().unwrap();
        for side in ["alpha", "beta"] {
            write(dir.path(), &format!("{side}/concepts/raft.md"), "# Raft\n");
            for n in 0..20 {
                write(
                    dir.path(),
                    &format!("{side}/log/entry-{n}.md"),
                    &format!("# Entry {side} {n}\nSee [[concepts/raft]].\n"),
                );
            }
        }
        let ix = indexer_at(dir.path());
        let stats = ix.index_workspace().unwrap();
        assert_eq!(links(&ix), []);
        assert_eq!(stats.edges_pending, 40);

        // Once only one is left, the name is clear.
        std::fs::remove_file(dir.path().join("beta/concepts/raft.md")).unwrap();
        ix.index_workspace().unwrap();
        let after = links(&ix);
        assert_eq!(after.len(), 40);
        assert!(after.iter().all(|(_, to, _)| to == "alpha/concepts/raft"));
    }

    #[cfg(all(feature = "ast", feature = "obsidian"))]
    #[test]
    fn symbol_refs_to_a_shared_qualified_name_stay_pending() {
        let dir = tempdir().unwrap();
        for side in ["alpha", "beta"] {
            write(
                dir.path(),
                &format!("{side}/Cargo.toml"),
                &format!("[package]\nname = \"{side}\"\n"),
            );
            write(
                dir.path(),
                &format!("{side}/src/log.rs"),
                "pub fn compact() {}\n",
            );
            for n in 0..20 {
                write(
                    dir.path(),
                    &format!("{side}/docs/entry-{n}.md"),
                    &format!("# Entry {side} {n}\nSee symbol:log::compact here.\n"),
                );
            }
        }
        let ix = indexer_at(dir.path());
        ix.index_workspace().unwrap();
        // `log::compact` fits one function in each crate, so no link guesses one.
        assert_eq!(links(&ix), []);
        assert_eq!(ix.database().count_pending_links().unwrap(), 40);
    }

    #[cfg(all(feature = "ast", feature = "obsidian"))]
    #[test]
    fn method_refs_with_a_full_path_link_to_the_method() {
        // The generated module map writes impl methods as crate::module::Type::method.
        let dir = tempdir().unwrap();
        write(
            dir.path(),
            "Cargo.toml",
            "[package]\nname = \"demo-core\"\n",
        );
        write(
            dir.path(),
            "src/belief.rs",
            "pub struct OneCell;\nimpl OneCell {\n    pub fn revise(&self) {}\n}\npub fn revise() {}\n",
        );
        write(
            dir.path(),
            "tests/session.rs",
            "pub struct Store;\nimpl Store {\n    pub fn revise(&self) {}\n}\n",
        );
        write(
            dir.path(),
            "docs/map.md",
            "# Map\n- symbol:demo-core::belief::OneCell::revise\n- symbol:demo-core::belief::revise\n",
        );
        let ix = indexer_at(dir.path());
        ix.index_workspace().unwrap();
        let got: Vec<String> = links(&ix)
            .into_iter()
            .filter(|(from, _, _)| from == "docs/map")
            .map(|(_, to, _)| to)
            .collect();
        assert_eq!(
            got,
            [
                "symbol/demo-core/belief/OneCell::revise",
                "symbol/demo-core/belief/revise"
            ]
        );
    }

    #[cfg(all(feature = "ast", feature = "obsidian"))]
    #[test]
    fn bare_symbol_ref_shared_by_several_items_stays_pending() {
        let dir = tempdir().unwrap();
        write(
            dir.path(),
            "Cargo.toml",
            "[package]\nname = \"demo-core\"\n",
        );
        write(dir.path(), "src/kernel.rs", "pub struct Key;\n");
        write(dir.path(), "tests/session.rs", "pub struct Key;\n");
        write(dir.path(), "src/only.rs", "pub struct Unique;\n");
        write(
            dir.path(),
            "docs/note.md",
            "# Note\nSee symbol:Key and symbol:Unique.\n",
        );
        let ix = indexer_at(dir.path());
        ix.index_workspace().unwrap();
        let got: Vec<String> = links(&ix)
            .into_iter()
            .filter(|(from, _, _)| from == "docs/note")
            .map(|(_, to, _)| to)
            .collect();
        assert_eq!(got, ["symbol/demo-core/only/Unique"]);
        assert_eq!(ix.database().count_pending_links().unwrap(), 1);

        // A second sync keeps it pending instead of picking the alias owner.
        ix.index_workspace().unwrap();
        assert_eq!(ix.database().count_pending_links().unwrap(), 1);
    }

    #[cfg(feature = "obsidian")]
    #[test]
    fn single_file_index_still_links_short_names_at_once() {
        let dir = tempdir().unwrap();
        write(dir.path(), "docs/concepts/raft.md", "# Raft\n");
        write(dir.path(), "docs/log.md", "# Log\nSee [[concepts/raft]].\n");
        let ix = indexer_at(dir.path());
        let mut stats = SyncStats::default();
        for note in ["docs/concepts/raft.md", "docs/log.md"] {
            ix.index_markdown_file(&dir.path().join(note), &mut stats)
                .unwrap();
        }
        assert_eq!((stats.edges_created, stats.edges_pending), (1, 0));
    }
}
