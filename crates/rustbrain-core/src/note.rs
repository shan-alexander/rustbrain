//! Create structured Markdown notes for the brain (`note new`).

use crate::error::{BrainError, Result};
use crate::id::node_id_from_rel_path;
use crate::types::NodeType;
use std::path::{Path, PathBuf};

/// Options for [`create_note`].
#[derive(Debug, Clone)]
pub struct NoteNewOptions {
    /// Node type (`goal`, `adr`, `concept`, …).
    pub node_type: NodeType,
    /// Human title (also used for H1).
    pub title: String,
    /// Optional body text after the title (agents use `--note`).
    pub note: Option<String>,
    /// Optional extra tags.
    pub tags: Vec<String>,
    /// Optional aliases.
    pub aliases: Vec<String>,
    /// Subdirectory under workspace (default chosen from type).
    pub dir: Option<PathBuf>,
    /// If true, overwrite an existing file at the target path.
    pub force: bool,
    /// Optional SubBrain scope: places the note under that scope's first root
    /// `docs/...` when `dir` is unset, and sets frontmatter `scope:` for multi-brain.
    pub scope: Option<String>,
}

/// Result of creating a note on disk.
#[derive(Debug, Clone)]
pub struct NoteCreated {
    /// Absolute path written.
    pub path: PathBuf,
    /// Relative path from workspace.
    pub rel_path: PathBuf,
    /// Stable node id after next sync.
    pub node_id: String,
}

/// Default docs subdirectory for a node type.
pub fn default_dir_for_type(ty: &NodeType) -> &'static str {
    match ty {
        NodeType::Goal => "docs/goals",
        NodeType::Adr => "docs/adr",
        NodeType::Alternative => "docs/adr",
        NodeType::Concept => "docs/concepts",
        NodeType::Analysis => "docs/analysis",
        NodeType::Symbol => "docs/concepts",
        NodeType::Reference => "docs/concepts",
        NodeType::EdgeCase => "docs/edge_cases",
        // Root Keep a Changelog file is the hub; supplementary release notes live here.
        NodeType::Changelog => "docs/changelogs",
        NodeType::Plan => "docs/plans",
    }
}

/// Slugify a title into a filename stem.
pub fn slugify_title(title: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = false;
    for c in title.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    if out.is_empty() {
        "untitled".into()
    } else {
        out
    }
}

/// Create a Markdown note under the workspace.
///
/// Does **not** open SQLite — call [`crate::Brain::sync`] afterward to index.
pub fn create_note(workspace: &Path, opts: &NoteNewOptions) -> Result<NoteCreated> {
    if opts.title.trim().is_empty() {
        return Err(BrainError::other("note title must not be empty"));
    }

    let scope_id = opts
        .scope
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != crate::scopes::MAIN_SCOPE);

    let dir_rel = if let Some(d) = &opts.dir {
        d.clone()
    } else if let Some(sid) = scope_id {
        // Prefer first root of named SubBrain + type subdir.
        let m = crate::scopes::load_manifest(workspace)?;
        if let Some(sc) = m.find_scope(sid) {
            let root = sc.roots.first().map(|r| r.as_str()).unwrap_or("");
            PathBuf::from(root).join(default_dir_for_type(&opts.node_type))
        } else {
            // Imported-style default tree
            PathBuf::from(format!(
                "docs/subbrains/{}/{}",
                crate::scopes::sanitize_scope_id(sid)?,
                default_dir_for_type(&opts.node_type).trim_start_matches("docs/")
            ))
        }
    } else {
        PathBuf::from(default_dir_for_type(&opts.node_type))
    };
    let abs_dir = workspace.join(&dir_rel);
    std::fs::create_dir_all(&abs_dir)?;

    let stem = slugify_title(&opts.title);
    let filename = format!("{stem}.md");
    let abs_path = abs_dir.join(&filename);
    let rel_path = dir_rel.join(&filename);

    if abs_path.exists() && !opts.force {
        return Err(BrainError::other(format!(
            "note already exists: {} (use --force to overwrite)",
            rel_path.display()
        )));
    }

    let mut tags = opts.tags.clone();
    if tags.is_empty() {
        tags.push(opts.node_type.as_str().to_string());
    }

    let tags_yaml = format_yaml_list(&tags);
    let aliases_yaml = if opts.aliases.is_empty() {
        String::new()
    } else {
        format!("aliases: {}\n", format_yaml_list(&opts.aliases))
    };

    let body = opts.note.as_deref().unwrap_or("").trim();
    let body_section = if body.is_empty() {
        match opts.node_type {
            NodeType::Adr => {
                "\n## Status\n\nProposed\n\n## Context\n\n<!-- why this decision is needed -->\n\n## Decision\n\n<!-- what we decided -->\n\n## Consequences\n\n<!-- trade-offs -->\n"
                    .to_string()
            }
            NodeType::Goal => {
                "\n## Goals\n\n- \n\n## Non-goals\n\n- \n".to_string()
            }
            NodeType::Analysis => ANALYSIS_NOTE_TEMPLATE.to_string(),
            NodeType::Plan => PLAN_NOTE_TEMPLATE.to_string(),
            NodeType::Changelog => CHANGELOG_NOTE_TEMPLATE.to_string(),
            _ => "\n".to_string(),
        }
    } else {
        format!("\n{body}\n")
    };

    let status_yaml = if matches!(opts.node_type, NodeType::Plan) {
        "status: backlog\n"
    } else {
        ""
    };
    let scope_yaml = opts
        .scope
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| format!("scope: {}\n", yaml_text(s)))
        .unwrap_or_default();

    let content = format!(
        "---\n\
         tags: {tags_yaml}\n\
         node_type: {}\n\
         {status_yaml}\
         {scope_yaml}\
         {aliases_yaml}\
         ---\n\
         # {}\n\
         {body_section}",
        opts.node_type.as_str(),
        opts.title.trim(),
    );

    std::fs::write(&abs_path, content)?;

    let node_id = node_id_from_rel_path(&rel_path);
    Ok(NoteCreated {
        path: abs_path,
        rel_path,
        node_id,
    })
}

/// Scaffold body for empty analysis notes (episodic, not a decision).
const ANALYSIS_NOTE_TEMPLATE: &str = r#"
## Question / scope

<!-- What are we investigating? (crate comparison, perf, design options, data, …) -->

## When

<!-- ISO date/time is useful in the title or here, e.g. 2026-07-31 -->

## Findings

-

## Artifacts (optional)

<!-- Links or summaries of evidence: criterion `cargo bench` output, tables, logs, PRs, plots. Prefer paths/commands over pasting huge dumps. -->

-

## Recommendations (optional — not a decision)

<!-- Promotion path: if/when you commit, write an ADR and link it with [[…]]. -->

-

## Open questions / edge cases

-

## Related

<!-- [[goals/…]]  [[concepts/…]]  symbol:Type::method  [[docs/edge_cases/…]] -->

"#;

/// Scaffold for plans / roadmaps / tasklists / todos (not a decision; not ship history).
///
/// Status vocabulary (indexed densely on sync): backlog | in_progress | qa | done |
/// cancelled | blocked. Set overall with frontmatter `status:` and/or section headings
/// and checkboxes (`- [ ]` open, `- [x]` done, `- [/]` in progress, `- [~]` cancelled).
const PLAN_NOTE_TEMPLATE: &str = r#"
## Status

<!-- overall: backlog | in_progress | qa | done | cancelled | blocked -->
in_progress

## Intent

<!-- What outcome does this plan unlock? Link goals: [[docs/goals/…]] -->

## Backlog

- [ ] 

## In Progress

- [/] 

## QA

- [?] 

## Done

- [x] 

## Cancelled

- [~] 

## Blocked

- [!] 

## Priority / order

1. 

## Out of scope

- 

## Related

<!-- [[changelog]]  [[roadmap]]  [[docs/adr/…]]  analysis notes -->

"#;

/// Scaffold for supplementary changelog notes (prefer root CHANGELOG.md as hub).
const CHANGELOG_NOTE_TEMPLATE: &str = r#"
## Version

<!-- e.g. 0.4.0 — also update root CHANGELOG.md (Keep a Changelog) when shipping -->

## Summary

-

## Added

-

## Changed

-

## Fixed

-

## Related

<!-- Prefer the root hub: [[changelog]]  ADRs: [[docs/adr/…]] -->

"#;

fn format_yaml_list(items: &[String]) -> String {
    let inner = items
        .iter()
        .map(|item| yaml_text(item))
        .collect::<Vec<_>>()
        .join(", ");
    format!("[{inner}]")
}

/// Write `text` as a YAML scalar that reads back as the same string.
///
/// Ordinary words stay bare. Anything YAML could read as a number, a null, a
/// boolean, or syntax (`!Send`, `'static`, `&str`, `[u8]`) is double-quoted: one
/// bad scalar makes the whole frontmatter block unreadable.
fn yaml_text(text: &str) -> String {
    const RESERVED: [&str; 9] = ["null", "true", "false", "yes", "no", "on", "off", "y", "n"];
    let bare = text.starts_with(char::is_alphabetic)
        && text
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '-' | '_' | '.' | '/' | '+'))
        && !RESERVED.iter().any(|word| text.eq_ignore_ascii_case(word));
    if bare {
        return text.to_owned();
    }

    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for c in text.chars() {
        match c {
            '"' | '\\' => out.extend(['\\', c]),
            // Line breaks, and characters YAML does not allow unescaped.
            c if c.is_control() || matches!(c, '\u{2028}' | '\u{2029}' | '\u{feff}') => {
                out.push_str(&format!("\\u{:04X}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn creates_analysis_under_docs_analysis() {
        let dir = tempdir().unwrap();
        let created = create_note(
            dir.path(),
            &NoteNewOptions {
                node_type: NodeType::Analysis,
                title: "Criterion bench: query path".into(),
                note: Some(
                    "Compared baseline vs patched run_sql. p50 improved 12% on cold cache.".into(),
                ),
                tags: vec!["bench".into(), "criterion".into()],
                aliases: vec![],
                dir: None,
                force: false,
                scope: None,
            },
        )
        .unwrap();
        let rel = created.rel_path.to_string_lossy().replace('\\', "/");
        assert!(rel.starts_with("docs/analysis/"), "rel={rel}");
        let text = std::fs::read_to_string(&created.path).unwrap();
        assert!(text.contains("node_type: analysis"));
        assert!(text.contains("p50 improved"));
        assert!(text.contains("# Criterion bench: query path"));
    }

    #[test]
    fn analysis_empty_body_gets_scaffold_sections() {
        let dir = tempdir().unwrap();
        let created = create_note(
            dir.path(),
            &NoteNewOptions {
                node_type: NodeType::Analysis,
                title: "egui vs tauri".into(),
                note: None,
                tags: vec![],
                aliases: vec![],
                dir: None,
                force: false,
                scope: None,
            },
        )
        .unwrap();
        let text = std::fs::read_to_string(&created.path).unwrap();
        assert!(text.contains("## Question / scope"));
        assert!(text.contains("## Findings"));
        assert!(text.contains("## Recommendations"));
        assert!(text.contains("cargo bench"));
    }

    #[test]
    fn plan_scaffold_under_docs_plans() {
        let dir = tempdir().unwrap();
        let created = create_note(
            dir.path(),
            &NoteNewOptions {
                node_type: NodeType::Plan,
                title: "Q3 roadmap".into(),
                note: None,
                tags: vec![],
                aliases: vec![],
                dir: None,
                force: false,
                scope: None,
            },
        )
        .unwrap();
        let rel = created.rel_path.to_string_lossy().replace('\\', "/");
        assert!(rel.starts_with("docs/plans/"), "rel={rel}");
        let text = std::fs::read_to_string(&created.path).unwrap();
        assert!(text.contains("node_type: plan"));
        assert!(text.contains("status: backlog"));
        assert!(text.contains("## Backlog"));
        assert!(text.contains("- [ ]"));
        assert!(text.contains("## Done"));
    }

    #[test]
    fn creates_adr_with_body() {
        let dir = tempdir().unwrap();
        let created = create_note(
            dir.path(),
            &NoteNewOptions {
                node_type: NodeType::Adr,
                title: "Use SQLite".into(),
                note: Some("We need embedded storage.".into()),
                tags: vec!["storage".into()],
                aliases: vec![],
                dir: None,
                force: false,
                scope: None,
            },
        )
        .unwrap();
        assert!(created.path.exists());
        let text = std::fs::read_to_string(&created.path).unwrap();
        assert!(text.contains("node_type: adr"));
        assert!(text.contains("# Use SQLite"));
        assert!(text.contains("We need embedded storage."));
        assert_eq!(created.node_id, "docs/adr/use-sqlite");
    }

    #[test]
    fn refuses_overwrite_without_force() {
        let dir = tempdir().unwrap();
        let opts = NoteNewOptions {
            node_type: NodeType::Concept,
            title: "Dup".into(),
            note: None,
            tags: vec![],
            aliases: vec![],
            dir: None,
            force: false,
            scope: None,
        };
        create_note(dir.path(), &opts).unwrap();
        assert!(create_note(dir.path(), &opts).is_err());
    }

    #[cfg(feature = "obsidian")]
    #[test]
    fn frontmatter_text_reads_back_unchanged() {
        // YAML gives most of these a meaning of their own when they are bare.
        let words = [
            "raft",
            "crates/core",
            "c++",
            "Vec<T>",
            "'static",
            "&str",
            "!Send",
            "*const",
            "@team",
            "[u8]",
            "{}",
            "%lang",
            "`Arc`",
            "|x|",
            ">",
            "-",
            "?",
            ",",
            "a, b",
            "null",
            "~",
            "true",
            "No",
            "2024",
            "1.10",
            "",
            " padded ",
            "a: b",
            "x #y",
            "C:\\src",
            "C:\\my src",
            "say \"hi\"",
            "caf\u{e9}",
            "line\n---\nbreak",
            "tab\t",
            "\u{7f}\u{85}\u{2028}\u{feff}",
        ];
        let dir = tempdir().unwrap();
        for word in words {
            let created = create_note(
                dir.path(),
                &NoteNewOptions {
                    node_type: NodeType::Adr,
                    title: "Any".into(),
                    note: Some("Body.".into()),
                    tags: vec![word.into(), "last".into()],
                    aliases: vec![word.into()],
                    dir: Some("docs".into()),
                    force: true,
                    scope: Some("2024".into()),
                },
            )
            .unwrap();
            let text = std::fs::read_to_string(&created.path).unwrap();
            let (fm, body) = crate::obsidian::parse_frontmatter(&text);
            let fm = fm.unwrap_or_else(|| panic!("{word:?}: unreadable frontmatter\n{text}"));
            assert_eq!(fm.tags, [word, "last"], "{text}");
            assert_eq!(fm.aliases, [word], "{text}");
            assert_eq!(fm.node_type.as_deref(), Some("adr"), "{text}");
            // A bare 2024 is a number, which scope lookup does not accept.
            assert_eq!(fm.extra["scope"].as_str(), Some("2024"), "{text}");
            assert!(body.starts_with("# Any\n"), "{text}");
        }
    }

    #[test]
    fn ordinary_words_stay_unquoted() {
        let items = ["raft", "crates/core", "node-id", "v1.2", "caf\u{e9}"].map(String::from);
        assert_eq!(
            format_yaml_list(&items),
            "[raft, crates/core, node-id, v1.2, caf\u{e9}]"
        );
    }
}
