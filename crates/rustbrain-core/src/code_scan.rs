//! Tracks Markdown code regions while scanning a note from start to end.
//!
//! WikiLink and `symbol:` extraction, and link discovery, skip code so that a
//! sample such as `[[target]]` inside a code block is not treated as a link.

/// Position in a Markdown scan: whether the current line is inside a fenced code block.
///
/// Follows CommonMark fenced code blocks: an opening fence is 3 or more backticks or
/// tildes, indented by at most 3 spaces; the closing fence uses the same character,
/// is at least as long, and has nothing after it except spaces. A backtick fence's
/// info string cannot contain a backtick. Inline code is a run of backticks closed
/// by a run of the same length; a run with no closer is literal text.
#[derive(Default)]
pub(crate) struct CodeScan {
    fence: Option<(u8, usize)>,
}

impl CodeScan {
    /// If code starts at or covers byte `i`, return the byte index where the scan resumes.
    ///
    /// Call this at increasing positions only, and resume at the returned index.
    /// `i` must be a line start whenever it is the first byte of a line, which holds
    /// when the caller resumes at returned indexes or advances by whole characters.
    pub(crate) fn skip_code(&mut self, bytes: &[u8], i: usize) -> Option<usize> {
        if i >= bytes.len() {
            return None;
        }
        if i == 0 || bytes[i - 1] == b'\n' {
            let end = line_end(bytes, i);
            match fence_marker(bytes, i, end) {
                Some(marker) => match self.fence {
                    None => {
                        // A backtick fence cannot carry backticks in its info string.
                        let info_ok = marker.ch == b'~'
                            || !bytes[marker.after..content_end(bytes, end)].contains(&b'`');
                        if info_ok {
                            self.fence = Some((marker.ch, marker.len));
                            return Some(end);
                        }
                    }
                    Some((ch, len)) => {
                        let rest_blank = bytes[marker.after..content_end(bytes, end)]
                            .iter()
                            .all(|&b| b == b' ' || b == b'\t');
                        if marker.ch == ch && marker.len >= len && rest_blank {
                            self.fence = None;
                        }
                        return Some(end);
                    }
                },
                None if self.fence.is_some() => return Some(end),
                None => {}
            }
        } else if self.fence.is_some() {
            return Some(line_end(bytes, i));
        }

        if bytes[i] == b'`' {
            let run = run_len(bytes, i, b'`');
            let mut j = i + run;
            while j < bytes.len() {
                if bytes[j] == b'`' {
                    let close = run_len(bytes, j, b'`');
                    if close == run {
                        return Some(j + close);
                    }
                    j += close;
                } else {
                    j += 1;
                }
            }
            // No closer: the backticks are literal text.
            return Some(i + run);
        }
        None
    }
}

struct FenceMarker {
    ch: u8,
    len: usize,
    after: usize,
}

/// Fence marker on the line `start..end`, if the line begins with one.
fn fence_marker(bytes: &[u8], start: usize, end: usize) -> Option<FenceMarker> {
    let limit = content_end(bytes, end);
    let mut j = start;
    while j < limit && bytes[j] == b' ' && j - start < 4 {
        j += 1;
    }
    if j - start > 3 || j >= limit {
        return None;
    }
    let ch = bytes[j];
    if ch != b'`' && ch != b'~' {
        return None;
    }
    let len = run_len(bytes, j, ch);
    if len < 3 {
        return None;
    }
    Some(FenceMarker {
        ch,
        len,
        after: j + len,
    })
}

fn run_len(bytes: &[u8], i: usize, ch: u8) -> usize {
    bytes[i..].iter().take_while(|&&b| b == ch).count()
}

/// Index just past the line's newline, or the end of input.
fn line_end(bytes: &[u8], i: usize) -> usize {
    bytes[i..]
        .iter()
        .position(|&b| b == b'\n')
        .map_or(bytes.len(), |p| i + p + 1)
}

/// End of the line's content, without its newline and a preceding carriage return.
fn content_end(bytes: &[u8], end: usize) -> usize {
    let mut e = end;
    if e > 0 && bytes[e - 1] == b'\n' {
        e -= 1;
    }
    if e > 0 && bytes[e - 1] == b'\r' {
        e -= 1;
    }
    e
}

#[cfg(test)]
mod code_scan_tests {
    use super::CodeScan;

    /// Byte ranges the scanner treats as code.
    fn code_ranges(text: &str) -> Vec<(usize, usize)> {
        let bytes = text.as_bytes();
        let mut scan = CodeScan::default();
        let mut out = Vec::new();
        let mut i = 0;
        while i < bytes.len() {
            if let Some(next) = scan.skip_code(bytes, i) {
                assert!(next > i);
                out.push((i, next));
                i = next;
            } else {
                i += 1;
            }
        }
        out
    }

    fn visible(text: &str) -> String {
        let mut out = text.as_bytes().to_vec();
        for (a, b) in code_ranges(text) {
            for x in &mut out[a..b] {
                if *x != b'\n' {
                    *x = b'.';
                }
            }
        }
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn tilde_and_indented_fences_are_code() {
        assert_eq!(
            visible("a\n~~~\n[[x]]\n~~~\nb\n"),
            "a\n...\n.....\n...\nb\n"
        );
        assert_eq!(
            visible("  ```\n[[x]]\n  ```\n[[y]]"),
            ".....\n.....\n.....\n[[y]]"
        );
    }

    #[test]
    fn longer_fence_holds_shorter_fence() {
        let text = "````md\n```\n[[x]]\n```\n````\n[[y]]";
        assert_eq!(visible(text), "......\n...\n.....\n...\n....\n[[y]]");
    }

    #[test]
    fn unmatched_backtick_is_literal() {
        // A backtick with no later backtick is literal, so the link after it counts.
        assert_eq!(visible("It`s fine. See [[x]]."), "It.s fine. See [[x]].");
        // Two single backticks pair up, even across words.
        assert_eq!(visible("a `b` c"), "a ... c");
    }

    #[test]
    fn double_backtick_span_holds_single_backtick() {
        assert_eq!(visible("``a ` [[x]]`` [[y]]"), "............. [[y]]");
    }

    #[test]
    fn unclosed_fence_runs_to_the_end() {
        assert_eq!(visible("a\n~~~\n[[x]]"), "a\n...\n.....");
    }

    #[test]
    fn backtick_info_string_with_backtick_is_not_a_fence() {
        assert_eq!(visible("``` a ` b\n[[x]]"), "... a . b\n[[x]]");
    }
}
