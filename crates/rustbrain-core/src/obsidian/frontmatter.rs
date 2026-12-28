//! YAML frontmatter parsing for Obsidian-style Markdown notes.

use serde::de::{Error as DeError, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
use std::collections::HashMap;
use std::fmt;

/// Parsed YAML frontmatter metadata from a Markdown file.
///
/// `tags` and `aliases` are normally YAML lists. An empty value counts as an
/// empty list and a single value as a list, since editors such as Obsidian
/// write both. Empty list items are skipped.
///
/// ```
/// use rustbrain_core::parse_frontmatter;
///
/// let note = "---\ntags: raft, consensus\naliases:\nnode_type: adr\n---\n# Raft\n";
/// let (fm, body) = parse_frontmatter(note);
/// let fm = fm.expect("valid frontmatter");
/// assert_eq!(fm.tags, ["raft", "consensus"]);
/// assert!(fm.aliases.is_empty());
/// assert_eq!(fm.node_type.as_deref(), Some("adr"));
/// assert_eq!(body, "# Raft\n");
/// ```
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Frontmatter {
    /// Note tags. A single string is split on commas and whitespace.
    #[serde(default, deserialize_with = "tag_list")]
    pub tags: Vec<String>,
    /// Optional rustbrain node type (`concept`, `adr`, …).
    #[serde(default)]
    pub node_type: Option<String>,
    /// Obsidian-style aliases. A single string is one alias and is not split.
    #[serde(default, deserialize_with = "text_list")]
    pub aliases: Vec<String>,
    /// Additional free-form fields (e.g. `title`).
    #[serde(flatten)]
    pub extra: HashMap<String, serde_yaml_ng::Value>,
}

/// A YAML value read as either one piece of text or a list.
enum TextOrList {
    Text(String),
    List(Vec<String>),
}

impl<'de> Deserialize<'de> for TextOrList {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct TextOrListVisitor;

        impl<'de> Visitor<'de> for TextOrListVisitor {
            type Value = TextOrList;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a list, a single value or nothing")
            }

            fn visit_unit<E: DeError>(self) -> Result<TextOrList, E> {
                Ok(TextOrList::List(Vec::new()))
            }

            fn visit_str<E: DeError>(self, v: &str) -> Result<TextOrList, E> {
                Ok(TextOrList::Text(v.to_owned()))
            }

            fn visit_bool<E: DeError>(self, v: bool) -> Result<TextOrList, E> {
                Ok(TextOrList::Text(v.to_string()))
            }

            fn visit_i64<E: DeError>(self, v: i64) -> Result<TextOrList, E> {
                Ok(TextOrList::Text(v.to_string()))
            }

            fn visit_u64<E: DeError>(self, v: u64) -> Result<TextOrList, E> {
                Ok(TextOrList::Text(v.to_string()))
            }

            fn visit_f64<E: DeError>(self, v: f64) -> Result<TextOrList, E> {
                Ok(TextOrList::Text(v.to_string()))
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<TextOrList, A::Error> {
                let mut items = Vec::new();
                // Asking for text keeps a number as written: `1.10` stays `1.10`.
                while let Some(item) = seq.next_element::<Option<String>>()? {
                    items.extend(item);
                }
                Ok(TextOrList::List(items))
            }
        }

        deserializer.deserialize_any(TextOrListVisitor)
    }
}

fn tag_list<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<String>, D::Error> {
    Ok(match TextOrList::deserialize(deserializer)? {
        TextOrList::List(items) => items,
        TextOrList::Text(text) => text
            .split(|c: char| c == ',' || c.is_whitespace())
            .filter(|tag| !tag.is_empty())
            .map(str::to_owned)
            .collect(),
    })
}

fn text_list<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<String>, D::Error> {
    Ok(match TextOrList::deserialize(deserializer)? {
        TextOrList::List(items) => items,
        TextOrList::Text(text) => {
            let text = text.trim();
            if text.is_empty() {
                Vec::new()
            } else {
                vec![text.to_owned()]
            }
        }
    })
}

/// The YAML text of a closed leading frontmatter block, and the body after it.
///
/// `None` when the note does not open with `---` or the block is never closed.
fn split_frontmatter(markdown: &str) -> Option<(&str, &str)> {
    let trimmed = crate::id::strip_byte_order_mark(markdown).trim_start();
    if !trimmed.starts_with("---") {
        return None;
    }
    let rest = &trimmed[3..];
    // Allow optional trailing spaces after opening ---
    let rest = rest.strip_prefix('\n').unwrap_or(rest);
    let end_idx = rest.find("\n---")?;
    let body = rest[end_idx + 4..].trim_start_matches('\n');
    Some((&rest[..end_idx], body))
}

/// Why a note's leading frontmatter block could not be read.
///
/// `sync` still indexes such a note, but without its frontmatter: the type,
/// title, tags, aliases and scope in the block are lost, and the raw block
/// stays in the indexed text. [`parse_frontmatter`] cannot tell this case
/// apart from a note without frontmatter, so use this to report it.
///
/// Returns `None` when the note has no closed frontmatter block or the block
/// reads as frontmatter. A block holding only `null` or `~` counts as empty
/// frontmatter. A leading byte order mark is ignored.
///
/// ```
/// use rustbrain_core::frontmatter_problem;
///
/// let broken = "---\nnode_type: adr\ntags: [storage, raft\n---\n# Use Raft\n";
/// let problem = frontmatter_problem(broken).expect("unclosed flow sequence");
/// assert!(problem.contains("flow sequence"), "{problem}");
///
/// assert_eq!(frontmatter_problem("---\nnode_type: adr\n---\n# Use Raft\n"), None);
/// assert_eq!(frontmatter_problem("---\n\n---\n# Empty block\n"), None);
/// // A leading horizontal rule is not a frontmatter block.
/// assert_eq!(frontmatter_problem("---\n# Title\n"), None);
/// ```
pub fn frontmatter_problem(markdown: &str) -> Option<String> {
    let (yaml, _) = split_frontmatter(markdown)?;
    match serde_yaml_ng::from_str::<Frontmatter>(yaml) {
        Ok(_) => None,
        // `---` / `null` / `---` is an empty block, not a broken one.
        Err(_)
            if matches!(
                serde_yaml_ng::from_str::<serde_yaml_ng::Value>(yaml),
                Ok(serde_yaml_ng::Value::Null)
            ) =>
        {
            None
        }
        Err(err) => Some(err.to_string()),
    }
}

/// Parse a YAML frontmatter block from a markdown header (`--- ... ---`).
///
/// A leading byte order mark is ignored.
///
/// On malformed YAML, returns `(None, original markdown)` without panicking.
pub fn parse_frontmatter(markdown: &str) -> (Option<Frontmatter>, &str) {
    if let Some((yaml_str, body)) = split_frontmatter(markdown) {
        match serde_yaml_ng::from_str::<Frontmatter>(yaml_str) {
            Ok(fm) => return (Some(fm), body),
            Err(_) => return (None, markdown),
        }
    }

    (None, markdown)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_frontmatter_basic() {
        let content =
            "---\ntags: [consensus, raft]\nnode_type: concept\naliases: [Raft]\n---\n# Raft Consensus\nNotes here.";
        let (fm, body) = parse_frontmatter(content);
        assert!(fm.is_some());
        let fm = fm.unwrap();
        assert_eq!(fm.tags, vec!["consensus", "raft"]);
        assert_eq!(fm.node_type.as_deref(), Some("concept"));
        assert_eq!(fm.aliases, vec!["Raft"]);
        assert!(body.starts_with("# Raft Consensus"));
    }

    #[test]
    fn byte_order_mark_does_not_hide_the_block() {
        let (fm, body) =
            parse_frontmatter("\u{feff}---\r\nnode_type: adr\r\n---\r\n# Use Raft\r\n");
        assert_eq!(fm.unwrap().node_type.as_deref(), Some("adr"));
        assert_eq!(body.trim(), "# Use Raft");
    }

    #[test]
    fn no_frontmatter() {
        let (fm, body) = parse_frontmatter("# Hello");
        assert!(fm.is_none());
        assert_eq!(body, "# Hello");
    }

    fn parsed(yaml: &str) -> Frontmatter {
        let content = format!("---\n{yaml}\n---\n# T\n");
        let (fm, body) = parse_frontmatter(&content);
        assert_eq!(body, "# T\n", "frontmatter left in the body: {yaml}");
        fm.unwrap_or_else(|| panic!("frontmatter dropped: {yaml}"))
    }

    #[test]
    fn single_or_empty_list_fields_keep_the_other_fields() {
        for (yaml, tags, aliases) in [
            ("tags: raft", vec!["raft"], vec![]),
            ("tags: raft, consensus", vec!["raft", "consensus"], vec![]),
            ("tags: raft consensus", vec!["raft", "consensus"], vec![]),
            ("tags: 2026", vec!["2026"], vec![]),
            ("tags: true", vec!["true"], vec![]),
            ("tags:", vec![], vec![]),
            ("tags: ''", vec![], vec![]),
            ("tags:\n  - raft\n  -", vec!["raft"], vec![]),
            ("aliases:", vec![], vec![]),
            ("aliases: Raft Consensus", vec![], vec!["Raft Consensus"]),
            ("aliases: Lamport, Leslie", vec![], vec!["Lamport, Leslie"]),
        ] {
            let fm = parsed(&format!("node_type: adr\n{yaml}\nstatus: done"));
            assert_eq!(fm.tags, tags, "{yaml}");
            assert_eq!(fm.aliases, aliases, "{yaml}");
            assert_eq!(fm.node_type.as_deref(), Some("adr"), "{yaml}");
            assert_eq!(
                fm.extra.get("status").and_then(|v| v.as_str()),
                Some("done"),
                "{yaml}"
            );
        }
    }

    #[test]
    fn list_items_keep_their_text() {
        // Items are not split, and numbers keep the digits as written.
        let fm = parsed("tags: [1.10, 2026, two words]\naliases: [\"a, b\", 007]");
        assert_eq!(fm.tags, ["1.10", "2026", "two words"]);
        assert_eq!(fm.aliases, ["a, b", "007"]);
    }

    #[test]
    fn a_mapping_is_still_malformed() {
        let content = "---\ntags: {a: b}\n---\n# T\n";
        let (fm, body) = parse_frontmatter(content);
        assert!(fm.is_none());
        assert_eq!(body, content);
    }
}

#[cfg(test)]
mod problem_tests {
    use super::*;

    #[test]
    fn broken_blocks_are_reported_and_readable_ones_are_not() {
        for yaml in [
            "node_type: adr\ntags: [a, b",
            "node_type: adr\ntitle: x: y",
            "node_type: adr\n\tbad: 1",
            "- a\n- b",
            "just text",
        ] {
            let note = format!("---\n{yaml}\n---\n# T\n");
            assert!(parse_frontmatter(&note).0.is_none(), "{yaml}");
            assert!(frontmatter_problem(&note).is_some(), "not reported: {yaml}");
        }
        for note in [
            "---\nnode_type: adr\ntags: [a]\n---\n# T\n",
            "---\n\n---\n# T\n",
            "---\nnull\n---\n# T\n",
            "---\n~\n---\n# T\n",
            "---\n# T\nbody\n",
            "# T\n---\nx: [\n---\n",
            "\u{feff}---\r\nnode_type: adr\r\n---\r\n# T\r\n",
        ] {
            assert_eq!(frontmatter_problem(note), None, "{note:?}");
        }
        let bom_broken = "\u{feff}---\nnode_type: adr\ntags: [a, b\n---\n# T\n";
        assert!(frontmatter_problem(bom_broken).is_some());
    }
}
