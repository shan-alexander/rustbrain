//! Obsidian WikiLink (`[[...]]`) extraction.
//!
//! Links inside fenced code blocks and inline code spans are ignored.

use serde::{Deserialize, Serialize};

/// Parsed Obsidian WikiLink representation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WikiLink {
    /// Target note name / id fragment.
    pub target_node: String,
    /// Optional `#section` fragment.
    pub section: Option<String>,
    /// Optional display alias after `|`.
    pub display_alias: Option<String>,
}

impl WikiLink {
    /// Format as standard Obsidian markdown.
    pub fn to_markdown(&self) -> String {
        self.format_with_separator("|")
    }

    /// Format this link as a replacement for `original`, keeping an escaped alias
    /// separator so that a Markdown table keeps its columns.
    pub(crate) fn to_markdown_replacing(&self, original: &str) -> String {
        let escaped = original
            .split_once('|')
            .is_some_and(|(left, _)| left.ends_with('\\'));
        self.format_with_separator(if escaped { r"\|" } else { "|" })
    }

    fn format_with_separator(&self, sep: &str) -> String {
        match (&self.section, &self.display_alias) {
            (Some(sec), Some(alias)) => format!("[[{}#{}{sep}{}]]", self.target_node, sec, alias),
            (Some(sec), None) => format!("[[{}#{}]]", self.target_node, sec),
            (None, Some(alias)) => format!("[[{}{sep}{}]]", self.target_node, alias),
            (None, None) => format!("[[{}]]", self.target_node),
        }
    }
}

/// A WikiLink with byte offsets into the source markdown (`start` inclusive, `end` exclusive).
///
/// Offsets cover the full `[[...]]` token and are guaranteed UTF-8 char boundaries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WikiLinkSpan {
    /// Parsed link.
    pub link: WikiLink,
    /// Byte offset of the opening `[[`.
    pub start: usize,
    /// Byte offset after the closing `]]`.
    pub end: usize,
}

/// Extract all WikiLinks from markdown, skipping fenced and inline code.
///
/// Both `[[Note|Alias]]` and the escaped form used in Obsidian tables,
/// `[[Note\|Alias]]`, refer to `Note` with the display alias `Alias`.
///
/// # Examples
///
/// ```
/// use rustbrain_core::extract_wikilinks;
///
/// let links = extract_wikilinks(r"| [[docs/raft#Leaders\|Raft]] |");
/// assert_eq!(links[0].target_node, "docs/raft");
/// assert_eq!(links[0].section.as_deref(), Some("Leaders"));
/// assert_eq!(links[0].display_alias.as_deref(), Some("Raft"));
/// ```
pub fn extract_wikilinks(markdown: &str) -> Vec<WikiLink> {
    extract_wikilink_spans(markdown)
        .into_iter()
        .map(|s| s.link)
        .collect()
}

/// Extract WikiLinks with absolute byte spans (for safe in-place rewrites).
pub fn extract_wikilink_spans(markdown: &str) -> Vec<WikiLinkSpan> {
    let mut links = Vec::new();
    let bytes = markdown.as_bytes();
    let len = bytes.len();
    let mut i = 0;
    let mut code = crate::id::CodeScan::default();

    while i < len {
        // Fenced blocks (``` or ~~~) and inline code spans are not links.
        if let Some(next) = code.skip_code(bytes, i) {
            i = next;
            continue;
        }

        if i + 1 < len && bytes[i] == b'[' && bytes[i + 1] == b'[' {
            let open = i;
            let start = i + 2;
            if let Some(rel_end) = markdown[start..].find("]]") {
                let inner = &markdown[start..start + rel_end];
                let end = start + rel_end + 2;
                if !inner.trim().is_empty() && !inner.contains('\n') {
                    let (target_and_sec, display_alias) = match inner.split_once('|') {
                        Some((left, alias)) => {
                            // Obsidian tables escape the separator before the alias.
                            let left = left.strip_suffix('\\').unwrap_or(left);
                            (left.trim(), Some(alias.trim().to_string()))
                        }
                        None => (inner, None),
                    };

                    let mut sec_parts = target_and_sec.splitn(2, '#');
                    let target_node = sec_parts.next().unwrap_or("").trim().to_string();
                    let section = sec_parts.next().map(|s| s.trim().to_string());

                    if !target_node.is_empty()
                        && markdown.is_char_boundary(open)
                        && markdown.is_char_boundary(end)
                    {
                        links.push(WikiLinkSpan {
                            link: WikiLink {
                                target_node,
                                section,
                                display_alias,
                            },
                            start: open,
                            end,
                        });
                    }
                }
                i = end;
                continue;
            }
        }
        i += 1;
    }

    links
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_wikilinks_basic() {
        let text =
            "This relates to [[LogCompaction#Section|Log Compaction]] and [[RaftConsensus]].";
        let links = extract_wikilinks(text);
        assert_eq!(links.len(), 2);
        assert_eq!(links[0].target_node, "LogCompaction");
        assert_eq!(links[0].section.as_deref(), Some("Section"));
        assert_eq!(links[0].display_alias.as_deref(), Some("Log Compaction"));
        assert_eq!(links[1].target_node, "RaftConsensus");
        assert_eq!(
            links[0].to_markdown(),
            "[[LogCompaction#Section|Log Compaction]]"
        );
    }

    #[test]
    fn ignores_code_fences_and_inline() {
        let text = "See [[Real]] and `[[NotThis]]` and:\n```\n[[AlsoNot]]\n```\n[[Yes]]";
        let links = extract_wikilinks(text);
        let names: Vec<_> = links.iter().map(|l| l.target_node.as_str()).collect();
        assert_eq!(names, vec!["Real", "Yes"]);
    }

    #[test]
    fn ignores_tilde_indented_and_long_fences() {
        let text = "[[A]]\n~~~\n[[Tilde]]\n~~~\n  ```\n[[Indented]]\n  ```\n````md\n```\n[[Inner]]\n```\n````\n[[B]]";
        let names: Vec<_> = extract_wikilinks(text)
            .into_iter()
            .map(|l| l.target_node)
            .collect();
        assert_eq!(names, vec!["A", "B"]);
    }

    #[test]
    fn stray_backtick_does_not_hide_later_links() {
        let links = extract_wikilinks("It`s fine. See [[Later]].");
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].target_node, "Later");
    }

    #[test]
    fn spans_roundtrip_slice() {
        let text = "A [[foo|Foo]] B";
        let spans = extract_wikilink_spans(text);
        assert_eq!(spans.len(), 1);
        assert_eq!(&text[spans[0].start..spans[0].end], "[[foo|Foo]]");
        assert_eq!(spans[0].link.to_markdown(), "[[foo|Foo]]");
    }

    #[test]
    fn extracts_escaped_table_aliases() {
        let text = concat!(
            "| Link | Section | Embedded |\r\n",
            "| --- | --- | --- |\r\n",
            r"| [[docs/raft\|Raft]] | [[docs/raft#Leaders\|Élection]] | ![[docs/raft\|図 \| two\|alias]] |",
        );
        let spans = extract_wikilink_spans(text);
        assert_eq!(spans.len(), 3);
        assert_eq!(spans[0].link.target_node, "docs/raft");
        assert_eq!(spans[0].link.section, None);
        assert_eq!(spans[0].link.display_alias.as_deref(), Some("Raft"));
        assert_eq!(spans[1].link.target_node, "docs/raft");
        assert_eq!(spans[1].link.section.as_deref(), Some("Leaders"));
        assert_eq!(spans[1].link.display_alias.as_deref(), Some("Élection"));
        assert_eq!(spans[2].link.target_node, "docs/raft");
        assert_eq!(&text[spans[0].start..spans[0].end], r"[[docs/raft\|Raft]]");

        assert_eq!(
            spans[2].link.display_alias.as_deref(),
            Some(r"図 \| two\|alias")
        );

        let more =
            extract_wikilinks(r"[[ Raft \| Yes ]] [[\|Empty]] [[#Local\|Local]] `[[Code\|Code]]`");
        assert_eq!(more.len(), 1);
        assert_eq!(more[0].target_node, "Raft");
        assert_eq!(more[0].display_alias.as_deref(), Some("Yes"));
    }
}
