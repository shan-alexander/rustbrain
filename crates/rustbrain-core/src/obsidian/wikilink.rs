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
        match (&self.section, &self.display_alias) {
            (Some(sec), Some(alias)) => format!("[[{}#{}|{}]]", self.target_node, sec, alias),
            (Some(sec), None) => format!("[[{}#{}]]", self.target_node, sec),
            (None, Some(alias)) => format!("[[{}|{}]]", self.target_node, alias),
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
pub fn extract_wikilinks(markdown: &str) -> Vec<WikiLink> {
    extract_wikilink_spans(markdown)
        .into_iter()
        .map(|s| s.link)
        .collect()
}

/// Extract WikiLinks with absolute byte spans (for safe in-place rewrites).
///
/// A WikiLink must open and close on the same line. If an opening `[[` is not
/// closed on its line, it is ignored and scanning continues with the following
/// lines.
///
/// # Examples
///
/// ```
/// use rustbrain_core::extract_wikilink_spans;
///
/// let text = "Unfinished [[ note\nSee [[Raft]].";
/// let spans = extract_wikilink_spans(text);
/// assert_eq!(spans.len(), 1);
/// assert_eq!(&text[spans[0].start..spans[0].end], "[[Raft]]");
/// ```
pub fn extract_wikilink_spans(markdown: &str) -> Vec<WikiLinkSpan> {
    let mut links = Vec::new();
    let bytes = markdown.as_bytes();
    let len = bytes.len();
    let mut i = 0;
    let mut code = crate::id::CodeScan::default();
    // Links cannot start before this index on a line that has no closing `]]`.
    let mut unlinked_until = 0;

    while i < len {
        // Fenced blocks (``` or ~~~) and inline code spans are not links.
        if let Some(next) = code.skip_code(bytes, i) {
            i = next;
            continue;
        }

        if i + 1 < len && i >= unlinked_until && bytes[i] == b'[' && bytes[i + 1] == b'[' {
            let open = i;
            let start = i + 2;
            // A WikiLink ends on the line where it starts. Stop at the newline so
            // that an unclosed opening cannot swallow links or code on later lines.
            let mut close = start;
            while close < len && bytes[close] != b'\n' {
                if bytes[close] == b']' && bytes.get(close + 1) == Some(&b']') {
                    break;
                }
                close += 1;
            }
            let closed = close + 1 < len && bytes[close] == b']';
            if !closed {
                // No later opening on this line can close either. Keep scanning
                // byte by byte so that code starting later on the line is still seen.
                unlinked_until = close;
            }
            if closed {
                let inner = &markdown[start..close];
                let end = close + 2;
                if !inner.trim().is_empty() && !inner.contains('\n') {
                    let mut alias_parts = inner.splitn(2, '|');
                    let target_and_sec = alias_parts.next().unwrap_or("").trim();
                    let display_alias = alias_parts.next().map(|s| s.trim().to_string());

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
    fn unclosed_link_does_not_hide_links_on_later_lines() {
        for nl in ["\n", "\r\n"] {
            let text = [
                "Café [[ unfinished",
                "Another [[",
                "図 [[Raft#Leaders|Élection]] and [[Paxos]]",
                "[[Broken",
                "See [[docs/raft]].",
            ]
            .join(nl);
            let spans = extract_wikilink_spans(&text);
            let slices: Vec<_> = spans.iter().map(|s| &text[s.start..s.end]).collect();
            assert_eq!(
                slices,
                vec!["[[Raft#Leaders|Élection]]", "[[Paxos]]", "[[docs/raft]]"],
                "line ending {nl:?}"
            );
            assert_eq!(spans[0].link.target_node, "Raft");
            assert_eq!(spans[0].link.section.as_deref(), Some("Leaders"));
            assert_eq!(spans[0].link.display_alias.as_deref(), Some("Élection"));
        }
    }

    #[test]
    fn unclosed_link_does_not_skip_later_code_fences() {
        let text = [
            "[[ unfinished",
            "~~~",
            "Sample ]]",
            "~~~",
            "[[Visible]]",
            "~~~",
            "[[Hidden]]",
            "~~~",
        ]
        .join("\n");
        let names: Vec<_> = extract_wikilinks(&text)
            .into_iter()
            .map(|l| l.target_node)
            .collect();
        assert_eq!(names, vec!["Visible"]);
    }

    #[test]
    fn multiline_and_code_wikilinks_remain_ignored() {
        let text = [
            "[[Split",
            "Link]]",
            "~~~",
            "[[InsideCode]]",
            "~~~",
            r"`[[InlineCode]]` [[Last]]",
        ]
        .join("\n");
        let names: Vec<_> = extract_wikilinks(&text)
            .into_iter()
            .map(|l| l.target_node)
            .collect();
        assert_eq!(names, vec!["Last"]);
    }

    #[test]
    fn spans_roundtrip_slice() {
        let text = "A [[foo|Foo]] B";
        let spans = extract_wikilink_spans(text);
        assert_eq!(spans.len(), 1);
        assert_eq!(&text[spans[0].start..spans[0].end], "[[foo|Foo]]");
        assert_eq!(spans[0].link.to_markdown(), "[[foo|Foo]]");
    }
}
