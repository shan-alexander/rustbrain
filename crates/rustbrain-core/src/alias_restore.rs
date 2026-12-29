//! Restore aliases that a removed node had taken over from another surviving node.

use super::{is_walked_kind, report_skip, WalkLog, WorkspaceIndexer};
use crate::error::Result;
use crate::hubs::ProjectHub;
use crate::id::strip_byte_order_mark;
use crate::types::{Node, NodeType, SyncStats};
use rusqlite::{params, Connection};
use std::collections::HashSet;
use std::path::Path;

/// Add the file stem, title, hub names and plan status to a note's frontmatter aliases.
pub(super) fn append_markdown_aliases(
    extra_aliases: &mut Vec<String>,
    workspace: &Path,
    node: &Node,
    hub: Option<ProjectHub>,
    body: &str,
    fm_status: Option<&str>,
) {
    let rel = node.file_path.as_deref().unwrap_or("");
    append_derived_aliases(
        extra_aliases,
        workspace,
        &MarkdownNames {
            rel,
            title: &node.title,
            is_plan: node.node_type == NodeType::Plan,
            hub,
            body,
            fm_status,
        },
    );
}

struct MarkdownNames<'a> {
    rel: &'a str,
    title: &'a str,
    is_plan: bool,
    hub: Option<ProjectHub>,
    body: &'a str,
    fm_status: Option<&'a str>,
}

fn append_derived_aliases(
    extra_aliases: &mut Vec<String>,
    workspace: &Path,
    names: &MarkdownNames<'_>,
) {
    if let Some(stem) = Path::new(names.rel).file_stem().and_then(|s| s.to_str()) {
        extra_aliases.push(stem.to_string());
    }
    extra_aliases.push(names.title.to_string());
    let status = names
        .fm_status
        .and_then(crate::plan_status::PlanStatus::parse);
    if let Some(h) = names.hub {
        for a in h.aliases() {
            extra_aliases.push((*a).to_string());
        }
        if h == ProjectHub::Readme {
            if let Some(name) = workspace.file_name().and_then(|n| n.to_str()) {
                extra_aliases.push(name.to_string());
            }
        }
        if h == ProjectHub::Changelog {
            // Recent SemVer labels from Keep a Changelog headings → FTS aliases.
            for v in crate::hubs::changelog_version_aliases(names.body, 8) {
                extra_aliases.push(v);
            }
        }
        // Plan hub aliases include overall status for resolution (e.g. "in_progress").
        if matches!(h, ProjectHub::Roadmap | ProjectHub::Backlog) {
            if let Some(st) = status {
                extra_aliases.push(st.as_str().to_string());
            }
        }
    }
    if names.is_plan {
        if let Some(st) = status {
            extra_aliases.push(st.as_str().to_string());
            extra_aliases.push(format!("status:{}", st.as_str()));
        }
    }
}

/// Aliases of a code symbol: its name, the method name alone, and the full path.
pub(super) fn symbol_aliases(
    crate_name: &str,
    module_path: &str,
    symbol_name: &str,
) -> Vec<String> {
    let mut aliases = Vec::with_capacity(3);
    aliases.push(symbol_name.to_string());
    if let Some((_, method)) = symbol_name.split_once("::") {
        aliases.push(method.to_string());
    }
    aliases.push(format!("{crate_name}::{module_path}::{symbol_name}"));
    aliases
}

enum Source {
    Markdown { title: String, is_plan: bool },
    Symbol([String; 3]),
}

struct Survivor {
    id: String,
    path: String,
    source: Source,
}

impl WorkspaceIndexer {
    /// Give each released alias to the surviving node with the smallest id that
    /// still declares it. The caller runs this in the transaction that removed
    /// the previous owners, so a failure leaves the old nodes in place.
    pub(super) fn restore_released_aliases(
        &self,
        conn: &Connection,
        released: &HashSet<String>,
        log: &WalkLog,
        stats: &mut SyncStats,
    ) -> Result<()> {
        if released.is_empty() {
            return Ok(());
        }
        let mut remaining = released.clone();
        let mut survivors = Vec::new();
        {
            let mut stmt = conn.prepare(
                "SELECT n.id, n.title, n.file_path, n.node_type,
                        s.crate_name, s.module_path, s.symbol_name
                 FROM nodes n
                 LEFT JOIN symbol_anchors s
                   ON n.node_type = 'symbol' AND s.symbol_hash = n.symbol_hash
                 WHERE n.file_path IS NOT NULL
                 ORDER BY n.id ASC",
            )?;
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                let id: String = row.get(0)?;
                let path: String = row.get(2)?;
                // Bundle imports are not backed by files of this workspace.
                if !log.live_ids.contains(&id)
                    && !log.failed_paths.contains(&path)
                    && is_walked_kind(&path)
                {
                    continue;
                }
                let ext = Path::new(&path).extension().and_then(|e| e.to_str());
                let source = match ext {
                    Some("md") => {
                        let node_type: String = row.get(3)?;
                        Source::Markdown {
                            title: row.get(1)?,
                            is_plan: node_type == NodeType::Plan.as_str(),
                        }
                    }
                    Some("rs") => {
                        match (
                            row.get::<_, Option<String>>(4)?,
                            row.get::<_, Option<String>>(5)?,
                            row.get::<_, Option<String>>(6)?,
                        ) {
                            (Some(c), Some(m), Some(n)) => Source::Symbol([c, m, n]),
                            _ => continue,
                        }
                    }
                    _ => continue,
                };
                survivors.push(Survivor { id, path, source });
            }
        }

        let mut insert =
            conn.prepare("INSERT OR IGNORE INTO node_aliases (alias, node_id) VALUES (?1, ?2)")?;
        for survivor in &survivors {
            if remaining.is_empty() {
                break;
            }
            let aliases = match &survivor.source {
                Source::Symbol([c, m, n]) => symbol_aliases(c, m, n),
                Source::Markdown { title, is_plan } => {
                    self.markdown_aliases_from_disk(&survivor.path, title, *is_plan, |path, e| {
                        if !log.failed_paths.contains(&survivor.path) {
                            report_skip(path, &e, stats);
                        }
                    })
                }
            };
            for alias in aliases {
                let key = alias.trim().to_lowercase();
                if let Some(key) = remaining.take(&key) {
                    insert.execute(params![key, survivor.id])?;
                }
            }
        }
        Ok(())
    }

    fn markdown_aliases_from_disk(
        &self,
        rel: &str,
        title: &str,
        is_plan: bool,
        on_error: impl FnOnce(&Path, crate::error::BrainError),
    ) -> Vec<String> {
        let hub = crate::hubs::detect_project_hub(Path::new(rel));
        let path = self.workspace.join(rel);
        // Keep what the stored node knows if its file cannot be read.
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(e) => {
                on_error(&path, e.into());
                Vec::new()
            }
        };
        let content = String::from_utf8_lossy(&bytes);
        let content = strip_byte_order_mark(&content);

        #[cfg(feature = "obsidian")]
        let (frontmatter, body) = crate::obsidian::parse_frontmatter(content);
        #[cfg(not(feature = "obsidian"))]
        let body: &str = content;

        #[cfg(feature = "obsidian")]
        let (mut aliases, fm_status) = match frontmatter {
            Some(fm) => {
                let status = fm
                    .extra
                    .get("status")
                    .or_else(|| fm.extra.get("state"))
                    .and_then(|v| v.as_str())
                    .map(str::to_string);
                (fm.aliases, status)
            }
            None => (Vec::new(), None),
        };
        #[cfg(feature = "obsidian")]
        let fm_status = fm_status.as_deref();
        #[cfg(not(feature = "obsidian"))]
        let (mut aliases, fm_status) = (Vec::<String>::new(), None::<&str>);

        append_derived_aliases(
            &mut aliases,
            &self.workspace,
            &MarkdownNames {
                rel,
                title,
                is_plan,
                hub,
                body,
                fm_status,
            },
        );
        aliases
    }
}
