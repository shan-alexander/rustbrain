//! Symbol reference parsing and stable symbol node IDs.
//!
//! Notes may reference code with `symbol:…` anchors. This module parses those
//! refs, builds canonical `symbol/…` node ids, and resolves them against the set
//! of indexed symbol nodes.

use crate::id::node_id_from_rel_path;
use std::path::Path;

/// Build the canonical node id for a code symbol.
///
/// Format: `symbol/{crate}/{module_path_with_dots}/{symbol_name}`
/// where `symbol_name` may be `Type::method` for impl methods.
pub fn symbol_node_id(crate_name: &str, module_path: &str, symbol_name: &str) -> String {
    let module = module_path.replace("::", ".").replace('/', ".");
    format!(
        "symbol/{}/{}/{}",
        sanitize_seg(crate_name),
        sanitize_seg(&module),
        sanitize_seg(symbol_name)
    )
}

fn sanitize_seg(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '.' || c == ':' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// A reference from a Markdown note to a code symbol.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SymbolRef {
    /// Raw text as written (e.g. `symbol:crate::foo::Bar` or `Bar`).
    pub raw: String,
    /// Optional crate qualifier.
    pub crate_name: Option<String>,
    /// Optional module path.
    pub module_path: Option<String>,
    /// Symbol name (may include `Type::method`).
    pub symbol_name: String,
}

/// Extract `symbol:…` references from Markdown body (outside code fences).
///
/// Supported forms:
/// - `symbol:Name`
/// - `symbol:module::Name`
/// - `symbol:crate::module::Name`
/// - WikiLinks `[[symbol:…]]` (target already extracted by wikilink parser — also scanned raw)
pub fn extract_symbol_refs(markdown: &str) -> Vec<SymbolRef> {
    let mut refs = Vec::new();
    let mut in_fence = false;
    let bytes = markdown.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if is_line_start(bytes, i) && i + 2 < bytes.len() && &bytes[i..i + 3] == b"```" {
            in_fence = !in_fence;
            i += 3;
            continue;
        }
        if in_fence {
            i += 1;
            continue;
        }
        if bytes[i] == b'`' {
            i += 1;
            while i < bytes.len() && bytes[i] != b'`' {
                i += 1;
            }
            if i < bytes.len() {
                i += 1;
            }
            continue;
        }

        // Match "symbol:" via bytes (ASCII) so multi-byte UTF-8 never hits
        // a mid-char str index (e.g. '→' after `i += 1` through text).
        if i + 7 <= bytes.len() && &bytes[i..i + 7] == b"symbol:" {
            // `i` is a char boundary if we only entered here after ASCII
            // advances or from a boundary; enforce for safety.
            if !markdown.is_char_boundary(i) {
                i += 1;
                continue;
            }
            let start = i + 7;
            if !markdown.is_char_boundary(start) {
                i += 1;
                continue;
            }
            let rest = &markdown[start..];
            let end_rel = rest
                .find(|c: char| {
                    c.is_whitespace()
                        || c == ']'
                        || c == ')'
                        || c == ','
                        || c == ';'
                        || c == '"'
                        || c == '\''
                })
                .unwrap_or(rest.len());
            // end_rel is a char boundary by construction of str::find.
            let raw_path = rest[..end_rel].trim_end_matches(['.', '!', '?', ':']);
            if !raw_path.is_empty() {
                if let Some(sym) = parse_symbol_path(raw_path) {
                    refs.push(sym);
                }
            }
            i = start + end_rel;
            continue;
        }
        i += 1;
    }
    refs
}

/// Parse `crate::module::Name` or `Name` into a [`SymbolRef`].
pub fn parse_symbol_path(raw: &str) -> Option<SymbolRef> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    let parts: Vec<&str> = raw.split("::").collect();
    match parts.len() {
        1 => Some(SymbolRef {
            raw: raw.to_string(),
            crate_name: None,
            module_path: None,
            symbol_name: parts[0].to_string(),
        }),
        2 => Some(SymbolRef {
            raw: raw.to_string(),
            crate_name: None,
            module_path: Some(parts[0].to_string()),
            symbol_name: parts[1].to_string(),
        }),
        n if n >= 3 => {
            let crate_name = parts[0].to_string();
            let symbol_name = parts[n - 1].to_string();
            let module_path = parts[1..n - 1].join("::");
            Some(SymbolRef {
                raw: raw.to_string(),
                crate_name: Some(crate_name),
                module_path: Some(module_path),
                symbol_name,
            })
        }
        _ => None,
    }
}

/// Resolve a symbol ref against known symbol node ids.
///
/// Matching priority:
/// 1. Exact full id if caller built one
/// 2. Exact `symbol_name` suffix unique match
/// 3. Unique `module::name` suffix
///
/// Names match in any letter case, and a bare name also matches methods. When
/// some matches have exactly the given name, only those count.
pub fn resolve_symbol_ref(
    sym: &SymbolRef,
    symbol_ids: &std::collections::HashSet<String>,
) -> Option<String> {
    match find_symbol_ref(sym, symbol_ids) {
        SymbolLookup::One(id) => Some(id),
        SymbolLookup::None | SymbolLookup::Ambiguous => None,
    }
}

/// Outcome of matching a symbol ref against the indexed symbol ids.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SymbolLookup {
    /// Exactly one symbol matches.
    One(String),
    /// No symbol matches.
    None,
    /// Several symbols match, so picking one would be a guess.
    Ambiguous,
}

/// Match a symbol ref against known symbol node ids.
///
/// Same rules as [`resolve_symbol_ref`], but tells "no match" apart from
/// "several matches".
pub(crate) fn find_symbol_ref(
    sym: &SymbolRef,
    symbol_ids: &std::collections::HashSet<String>,
) -> SymbolLookup {
    // Direct constructed id attempts
    if let (Some(c), Some(m)) = (&sym.crate_name, &sym.module_path) {
        let id = symbol_node_id(c, m, &sym.symbol_name);
        if symbol_ids.contains(&id) {
            return SymbolLookup::One(id);
        }
        // A method ref such as crate::module::Type::method is stored as
        // symbol/crate/module/Type::method, not symbol/crate/module.Type/method.
        if let Some((parent, ty)) = m.rsplit_once("::") {
            let id = symbol_node_id(c, parent, &format!("{ty}::{}", sym.symbol_name));
            if symbol_ids.contains(&id) {
                return SymbolLookup::One(id);
            }
        } else {
            let id = symbol_node_id(c, "crate", &format!("{m}::{}", sym.symbol_name));
            if symbol_ids.contains(&id) {
                return SymbolLookup::One(id);
            }
        }
    }

    let name = sym.symbol_name.to_lowercase();
    let mut hits: Vec<&String> = symbol_ids
        .iter()
        .filter(|id| {
            let last = id.rsplit('/').next().unwrap_or("");
            last.eq_ignore_ascii_case(&sym.symbol_name)
                || last.to_lowercase().ends_with(&format!("::{name}"))
                || last.to_lowercase() == name
        })
        .collect();

    if let Some(m) = &sym.module_path {
        let m_norm = m.replace("::", ".");
        // Module segments are joined with '.', and an impl method follows its
        // module after '/': belief::OneCell is belief/OneCell::revise.
        let m_slash = m.replace("::", "/");
        hits.retain(|id| id.contains(&m_norm) || id.contains(m) || id.contains(&m_slash));
    }
    if let Some(c) = &sym.crate_name {
        hits.retain(|id| id.contains(&format!("symbol/{c}/")) || id.contains(c));
    }

    // `Lift` also matches a method `Track::lift`; the item with that very name wins.
    let is_exact = |id: &&String| id.rsplit('/').next() == Some(sym.symbol_name.as_str());
    if hits.iter().any(is_exact) {
        hits.retain(is_exact);
    }

    hits.sort();
    hits.dedup();
    match hits.len() {
        0 => SymbolLookup::None,
        1 => SymbolLookup::One(hits[0].clone()),
        _ => SymbolLookup::Ambiguous,
    }
}

/// Resolve a symbol reference written in a note.
///
/// - A qualified ref (`Type::method`, `module::Name`, `crate::module::Name`) uses
///   only the symbol ids. It never falls back to its bare last name, which would
///   ignore the qualifier and could land on a different item.
/// - A bare name uses the symbol ids. When several symbols share it, the ref
///   stays unresolved instead of going to whichever symbol last claimed the
///   alias. Only a bare name that matches no symbol falls back to aliases and
///   titles, through `bare_fallback`.
pub(crate) fn resolve_symbol_link(
    raw_path: &str,
    symbol_ids: &std::collections::HashSet<String>,
    mut bare_fallback: impl FnMut(&str) -> Option<String>,
) -> Option<String> {
    let sym = parse_symbol_path(raw_path)?;
    match find_symbol_ref(&sym, symbol_ids) {
        SymbolLookup::One(id) => Some(id),
        SymbolLookup::Ambiguous => Option::None,
        SymbolLookup::None => {
            if sym.module_path.is_some() {
                Option::None
            } else {
                bare_fallback(&sym.symbol_name)
            }
        }
    }
}

/// Helper for docs path ids (re-export convenience).
pub fn note_id_from_path(workspace_rel: &Path) -> String {
    node_id_from_rel_path(workspace_rel)
}

fn is_line_start(bytes: &[u8], i: usize) -> bool {
    i == 0 || bytes[i - 1] == b'\n'
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn extract_symbol_refs_basic() {
        let md = "See symbol:demo::storage::Engine and symbol:compact_log.\n";
        let refs = extract_symbol_refs(md);
        assert_eq!(refs.len(), 2);
        assert_eq!(refs[0].symbol_name, "Engine");
        assert_eq!(refs[0].crate_name.as_deref(), Some("demo"));
        assert_eq!(refs[1].symbol_name, "compact_log");
    }

    #[test]
    fn ignores_fenced_symbol() {
        let md = "```\nsymbol:Hidden\n```\nsymbol:Visible\n";
        let refs = extract_symbol_refs(md);
        assert_eq!(refs.len(), 1);
        assert_eq!(refs[0].symbol_name, "Visible");
    }

    #[test]
    fn unicode_arrows_do_not_panic() {
        // Real docs often use '→' (3-byte UTF-8). Byte-stepping must not slice mid-char.
        let md = "Flow: UI → backend. See symbol:query_json for details.\n";
        let refs = extract_symbol_refs(md);
        assert_eq!(refs.len(), 1);
        assert_eq!(refs[0].symbol_name, "query_json");
    }

    #[test]
    fn exact_name_wins_over_other_case_and_methods() {
        let ids: HashSet<String> = [
            "lift/Lift",
            "lift/Key",
            "bug/Track::lift",
            "bug/LIFT",
            "bug/Key",
        ]
        .iter()
        .map(|id| format!("symbol/demo/{id}"))
        .collect();
        let resolve = |raw| resolve_symbol_ref(&parse_symbol_path(raw).unwrap(), &ids);
        assert_eq!(resolve("Lift").as_deref(), Some("symbol/demo/lift/Lift"));
        // No item is called `lift`, and three match it loosely.
        assert_eq!(resolve("lift"), None);
        // Two items share the exact name.
        assert_eq!(resolve("Key"), None);
        assert_eq!(resolve("bug::Key").as_deref(), Some("symbol/demo/bug/Key"));
    }

    #[test]
    fn full_path_method_refs_find_the_method() {
        let ids: HashSet<String> = [
            "symbol/demo-core/belief/OneCell::revise",
            "symbol/demo-core/belief/revise",
            "symbol/demo-core/tests.session/Store::revise",
            "symbol/demo-core/crate/Engine::open",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let resolve = |raw| resolve_symbol_ref(&parse_symbol_path(raw).unwrap(), &ids);
        assert_eq!(
            resolve("demo-core::belief::OneCell::revise").as_deref(),
            Some("symbol/demo-core/belief/OneCell::revise")
        );
        assert_eq!(
            resolve("demo-core::belief::revise").as_deref(),
            Some("symbol/demo-core/belief/revise")
        );
        assert_eq!(
            resolve("demo-core::Engine::open").as_deref(),
            Some("symbol/demo-core/crate/Engine::open")
        );
    }

    #[test]
    fn resolve_unique_suffix() {
        let mut ids = HashSet::new();
        ids.insert("symbol/demo/crate/StorageEngine".into());
        ids.insert("symbol/demo/crate/compact_log".into());
        let r = parse_symbol_path("StorageEngine").unwrap();
        assert_eq!(
            resolve_symbol_ref(&r, &ids).as_deref(),
            Some("symbol/demo/crate/StorageEngine")
        );
    }
}
