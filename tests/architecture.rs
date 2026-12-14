use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

const FORBIDDEN_IMAP_CRATES: &[&str] = &["imap", "imap_proto", "native_tls"];

#[derive(Clone, Debug, PartialEq, Eq)]
enum TokenKind {
    Ident(String),
    PathSep,
    Punct(char),
    Literal,
}

#[derive(Clone, Debug)]
struct Token {
    kind: TokenKind,
    line: usize,
}

impl Token {
    fn is_ident(&self, expected: &str) -> bool {
        matches!(&self.kind, TokenKind::Ident(ident) if ident == expected)
    }

    fn is_punct(&self, expected: char) -> bool {
        matches!(self.kind, TokenKind::Punct(ch) if ch == expected)
    }

    fn ident(&self) -> Option<&str> {
        match &self.kind {
            TokenKind::Ident(ident) => Some(ident.as_str()),
            _ => None,
        }
    }
}

fn src_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("src")
}

fn read_src_files() -> Vec<(String, PathBuf, String)> {
    let dir = src_dir();
    let mut files = Vec::new();
    let entries =
        fs::read_dir(&dir).unwrap_or_else(|err| panic!("failed to read {}: {err}", dir.display()));

    for entry in entries {
        let entry = entry.unwrap_or_else(|err| panic!("failed to read dir entry: {err}"));
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("rs") {
            continue;
        }
        let stem = path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap_or_else(|| panic!("non-UTF-8 Rust filename: {}", path.display()))
            .to_string();
        let content = fs::read_to_string(&path)
            .unwrap_or_else(|err| panic!("failed to read {}: {err}", path.display()));
        files.push((stem, path, content));
    }

    files.sort_by(|a, b| a.0.cmp(&b.0));
    files
}

fn tokenize_rust(source: &str) -> Vec<Token> {
    let bytes = source.as_bytes();
    let len = bytes.len();
    let mut tokens = Vec::new();
    let mut i = 0;
    let mut line = 1;

    while i < len {
        let b = bytes[i];

        // Whitespace
        if b.is_ascii_whitespace() {
            if b == b'\n' {
                line += 1;
            }
            i += 1;
            continue;
        }

        // Line comments (including `///` and `//!` doc comments)
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'/' {
            i += 2;
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }

        // Nested block comments `/* ... */`
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
            i += 2;
            let mut depth = 1usize;
            while i < len && depth > 0 {
                if bytes[i] == b'\n' {
                    line += 1;
                    i += 1;
                } else if bytes[i] == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
                    depth += 1;
                    i += 2;
                } else if bytes[i] == b'*' && i + 1 < len && bytes[i + 1] == b'/' {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            continue;
        }

        // Raw string / raw byte string / raw c-string literals: r"...", r#"..."#, br#"..."#, cr#"..."#
        if let Some((next_i, next_line)) = try_lex_raw_string(bytes, i, line) {
            tokens.push(Token {
                kind: TokenKind::Literal,
                line,
            });
            i = next_i;
            line = next_line;
            continue;
        }

        // Byte / C string literals: b"...", c"..."
        if (b == b'b' || b == b'c') && i + 1 < len && bytes[i + 1] == b'"' {
            let start_line = line;
            let (next_i, next_line) = lex_quoted_string(bytes, i + 1, line);
            tokens.push(Token {
                kind: TokenKind::Literal,
                line: start_line,
            });
            i = next_i;
            line = next_line;
            continue;
        }

        // Normal string literal: "..."
        if b == b'"' {
            let start_line = line;
            let (next_i, next_line) = lex_quoted_string(bytes, i, line);
            tokens.push(Token {
                kind: TokenKind::Literal,
                line: start_line,
            });
            i = next_i;
            line = next_line;
            continue;
        }

        // Byte char literal: b'a', b'\''
        if b == b'b' && i + 1 < len && bytes[i + 1] == b'\'' {
            let start_line = line;
            let (next_i, next_line) = lex_char_literal(bytes, i + 1, line);
            tokens.push(Token {
                kind: TokenKind::Literal,
                line: start_line,
            });
            i = next_i;
            line = next_line;
            continue;
        }

        // Char literal vs lifetime (`'a`, `'_`, `'static`)
        if b == b'\'' {
            if let Some((next_i, next_line)) = try_lex_char_literal(source, i, line) {
                tokens.push(Token {
                    kind: TokenKind::Literal,
                    line,
                });
                i = next_i;
                line = next_line;
            } else {
                tokens.push(Token {
                    kind: TokenKind::Punct('\''),
                    line,
                });
                i += 1;
            }
            continue;
        }

        // Raw identifier: r#ident
        if b == b'r' && i + 2 < len && bytes[i + 1] == b'#' && is_ident_start(bytes[i + 2]) {
            let start = i + 2;
            i = start + 1;
            while i < len && is_ident_continue(bytes[i]) {
                i += 1;
            }
            tokens.push(Token {
                kind: TokenKind::Ident(source[start..i].to_string()),
                line,
            });
            continue;
        }

        // Identifier
        if is_ident_start(b) {
            let start = i;
            i += 1;
            while i < len && is_ident_continue(bytes[i]) {
                i += 1;
            }
            tokens.push(Token {
                kind: TokenKind::Ident(source[start..i].to_string()),
                line,
            });
            continue;
        }

        // Path separator `::`
        if b == b':' && i + 1 < len && bytes[i + 1] == b':' {
            tokens.push(Token {
                kind: TokenKind::PathSep,
                line,
            });
            i += 2;
            continue;
        }

        // Single punctuation byte (non-ASCII outside strings/comments is skipped safely)
        if b.is_ascii() {
            tokens.push(Token {
                kind: TokenKind::Punct(b as char),
                line,
            });
            i += 1;
        } else {
            let ch = source[i..].chars().next().unwrap();
            i += ch.len_utf8();
        }
    }

    tokens
}

fn is_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_'
}

fn is_ident_continue(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn try_lex_raw_string(bytes: &[u8], start: usize, mut line: usize) -> Option<(usize, usize)> {
    let len = bytes.len();
    let prefix_len = if start + 1 < len
        && (bytes[start] == b'b' || bytes[start] == b'c')
        && bytes[start + 1] == b'r'
    {
        2
    } else if bytes[start] == b'r' {
        1
    } else {
        return None;
    };

    let mut pos = start + prefix_len;
    let mut hashes = 0usize;
    while pos < len && bytes[pos] == b'#' {
        hashes += 1;
        pos += 1;
    }
    if pos >= len || bytes[pos] != b'"' {
        return None;
    }
    pos += 1; // past opening `"`

    while pos < len {
        if bytes[pos] == b'\n' {
            line += 1;
            pos += 1;
            continue;
        }
        if bytes[pos] == b'"' {
            let mut matched = 0usize;
            while matched < hashes && pos + 1 + matched < len && bytes[pos + 1 + matched] == b'#' {
                matched += 1;
            }
            if matched == hashes {
                return Some((pos + 1 + hashes, line));
            }
        }
        pos += 1;
    }

    Some((len, line))
}

fn lex_quoted_string(bytes: &[u8], quote_pos: usize, mut line: usize) -> (usize, usize) {
    let len = bytes.len();
    let mut i = quote_pos + 1;
    while i < len {
        match bytes[i] {
            b'\\' => {
                if i + 1 < len {
                    if bytes[i + 1] == b'\n' {
                        line += 1;
                    }
                    i += 2;
                } else {
                    i += 1;
                }
            }
            b'"' => return (i + 1, line),
            b'\n' => {
                line += 1;
                i += 1;
            }
            _ => i += 1,
        }
    }
    (len, line)
}

fn lex_char_literal(bytes: &[u8], quote_pos: usize, mut line: usize) -> (usize, usize) {
    let len = bytes.len();
    let mut i = quote_pos + 1;
    while i < len {
        match bytes[i] {
            b'\\' => i = (i + 2).min(len),
            b'\'' => return (i + 1, line),
            b'\n' => {
                line += 1;
                return (i + 1, line);
            }
            _ => i += 1,
        }
    }
    (len, line)
}

fn try_lex_char_literal(source: &str, quote_pos: usize, line: usize) -> Option<(usize, usize)> {
    let rest = &source[quote_pos + 1..];
    let mut chars = rest.chars();
    let first = chars.next()?;
    if first == '\\' {
        return Some(lex_char_literal(source.as_bytes(), quote_pos, line));
    }
    if first == '\'' || first == '\n' || first == '\r' {
        return None;
    }
    if chars.next() == Some('\'') {
        return Some((quote_pos + 1 + first.len_utf8() + 1, line));
    }
    None
}

/// Remove `#[cfg(test)]` (and `#[cfg(all(test, ...))]`) items and `#![cfg(test)]`
/// blocks/file tails from a token stream, returning only production tokens.
fn strip_cfg_test_items(tokens: &[Token]) -> Vec<Token> {
    let mut out = Vec::with_capacity(tokens.len());
    let mut brace_depth = 0usize;
    let mut i = 0;

    while i < tokens.len() {
        // Inner `#![cfg(test)]` applies to the rest of the enclosing block or file.
        if i + 2 < tokens.len()
            && tokens[i].is_punct('#')
            && tokens[i + 1].is_punct('!')
            && tokens[i + 2].is_punct('[')
        {
            if let Some(close) = find_matching_delim(tokens, i + 2, '[', ']') {
                if is_cfg_test_attr_body(&tokens[i + 3..close]) {
                    if brace_depth == 0 {
                        break;
                    }
                    // Skip to the closing `}` of the enclosing block, keeping `}` balanced.
                    let mut j = close + 1;
                    let mut nested = 0usize;
                    while j < tokens.len() {
                        match tokens[j].kind {
                            TokenKind::Punct('{') => nested += 1,
                            TokenKind::Punct('}') if nested == 0 => {
                                out.push(tokens[j].clone());
                                brace_depth -= 1;
                                j += 1;
                                break;
                            }
                            TokenKind::Punct('}') => nested -= 1,
                            _ => {}
                        }
                        j += 1;
                    }
                    i = j;
                    continue;
                }
            }
        }

        // Outer `#[cfg(test)]` applies to the following item (after any sibling attributes).
        if i + 1 < tokens.len() && tokens[i].is_punct('#') && tokens[i + 1].is_punct('[') {
            if let Some(close) = find_matching_delim(tokens, i + 1, '[', ']') {
                if is_cfg_test_attr_body(&tokens[i + 2..close]) {
                    i = close + 1;
                    // Skip any stacked outer attributes attached to the same test item.
                    while i + 1 < tokens.len()
                        && tokens[i].is_punct('#')
                        && tokens[i + 1].is_punct('[')
                    {
                        if let Some(next_close) = find_matching_delim(tokens, i + 1, '[', ']') {
                            i = next_close + 1;
                        } else {
                            break;
                        }
                    }
                    i = skip_rust_item(tokens, i);
                    continue;
                }
            }
        }

        match tokens[i].kind {
            TokenKind::Punct('{') => brace_depth += 1,
            TokenKind::Punct('}') => brace_depth = brace_depth.saturating_sub(1),
            _ => {}
        }
        out.push(tokens[i].clone());
        i += 1;
    }

    out
}

fn is_cfg_test_attr_body(body: &[Token]) -> bool {
    if body.len() < 3 || !body[0].is_ident("cfg") || !body[1].is_punct('(') {
        return false;
    }
    let Some(close) = find_matching_delim(body, 1, '(', ')') else {
        return false;
    };
    if close + 1 != body.len() {
        return false;
    }
    let inner = &body[2..close];
    if inner.len() == 1 && inner[0].is_ident("test") {
        return true;
    }
    // Also match `cfg(all(test, ...))` or `cfg(all(..., test))`.
    if inner.len() >= 3 && inner[0].is_ident("all") && inner[1].is_punct('(') {
        if let Some(all_close) = find_matching_delim(inner, 1, '(', ')') {
            if all_close + 1 == inner.len() {
                return split_top_level_commas(&inner[2..all_close])
                    .into_iter()
                    .any(|part| part.len() == 1 && part[0].is_ident("test"));
            }
        }
    }
    false
}

fn split_top_level_commas(tokens: &[Token]) -> Vec<&[Token]> {
    let mut parts = Vec::new();
    let mut start = 0;
    let mut paren = 0usize;
    let mut bracket = 0usize;
    let mut brace = 0usize;
    let mut angle = 0usize;

    for (idx, tok) in tokens.iter().enumerate() {
        match tok.kind {
            TokenKind::Punct('(') => paren += 1,
            TokenKind::Punct(')') => paren = paren.saturating_sub(1),
            TokenKind::Punct('[') => bracket += 1,
            TokenKind::Punct(']') => bracket = bracket.saturating_sub(1),
            TokenKind::Punct('{') => brace += 1,
            TokenKind::Punct('}') => brace = brace.saturating_sub(1),
            TokenKind::Punct('<') => angle += 1,
            TokenKind::Punct('>')
                if idx == 0
                    || (!tokens[idx - 1].is_punct('-') && !tokens[idx - 1].is_punct('=')) =>
            {
                angle = angle.saturating_sub(1);
            }
            TokenKind::Punct(',') if paren == 0 && bracket == 0 && brace == 0 && angle == 0 => {
                parts.push(&tokens[start..idx]);
                start = idx + 1;
            }
            _ => {}
        }
    }
    if start <= tokens.len() {
        parts.push(&tokens[start..]);
    }
    parts
}

fn find_matching_delim(
    tokens: &[Token],
    open_idx: usize,
    open: char,
    close: char,
) -> Option<usize> {
    if open_idx >= tokens.len() || !tokens[open_idx].is_punct(open) {
        return None;
    }
    let mut depth = 0usize;
    for (idx, tok) in tokens.iter().enumerate().skip(open_idx) {
        if tok.is_punct(open) {
            depth += 1;
        } else if tok.is_punct(close) {
            depth -= 1;
            if depth == 0 {
                return Some(idx);
            }
        }
    }
    None
}

fn skip_visibility(tokens: &[Token], mut i: usize) -> usize {
    if i < tokens.len() && tokens[i].is_ident("pub") {
        i += 1;
        if i < tokens.len() && tokens[i].is_punct('(') {
            if let Some(close) = find_matching_delim(tokens, i, '(', ')') {
                i = close + 1;
            }
        }
    }
    i
}

fn skip_item_modifiers(tokens: &[Token], mut i: usize) -> usize {
    loop {
        if i >= tokens.len() {
            break;
        }
        if tokens[i].is_ident("default")
            || tokens[i].is_ident("unsafe")
            || tokens[i].is_ident("async")
        {
            i += 1;
            continue;
        }
        if tokens[i].is_ident("const")
            && i + 1 < tokens.len()
            && (tokens[i + 1].is_ident("fn")
                || tokens[i + 1].is_ident("unsafe")
                || tokens[i + 1].is_ident("extern"))
        {
            i += 1;
            continue;
        }
        if tokens[i].is_ident("extern") {
            i += 1;
            if i < tokens.len() && matches!(tokens[i].kind, TokenKind::Literal) {
                i += 1;
            }
            continue;
        }
        break;
    }
    i
}

fn skip_rust_item(tokens: &[Token], start: usize) -> usize {
    let mut i = skip_visibility(tokens, start);
    i = skip_item_modifiers(tokens, i);

    // `use`, `type`, `const`, and `static` items always terminate with a top-level `;`
    // even when they contain `{ ... }` (e.g. grouped imports or struct literals).
    let semicolon_only = i < tokens.len()
        && (tokens[i].is_ident("use")
            || tokens[i].is_ident("type")
            || tokens[i].is_ident("const")
            || tokens[i].is_ident("static"));

    let mut paren = 0usize;
    let mut bracket = 0usize;
    let mut brace = 0usize;

    while i < tokens.len() {
        match tokens[i].kind {
            TokenKind::Punct('(') => paren += 1,
            TokenKind::Punct(')') => paren = paren.saturating_sub(1),
            TokenKind::Punct('[') => bracket += 1,
            TokenKind::Punct(']') => bracket = bracket.saturating_sub(1),
            TokenKind::Punct('{') => {
                if !semicolon_only && paren == 0 && bracket == 0 && brace == 0 {
                    return find_matching_delim(tokens, i, '{', '}')
                        .map_or(tokens.len(), |close| close + 1);
                }
                brace += 1;
            }
            TokenKind::Punct('}') => brace = brace.saturating_sub(1),
            TokenKind::Punct(';') if paren == 0 && bracket == 0 && brace == 0 => {
                return i + 1;
            }
            _ => {}
        }
        i += 1;
    }

    tokens.len()
}

fn extract_crate_module_deps(
    tokens: &[Token],
    current_module: &str,
    known_modules: &BTreeSet<String>,
) -> BTreeSet<String> {
    let mut deps = BTreeSet::new();
    let mut i = 0;

    while i + 2 < tokens.len() {
        let is_root_module_prefix = (tokens[i].is_ident("crate") || tokens[i].is_ident("super"))
            && (i == 0 || tokens[i - 1].kind != TokenKind::PathSep);
        if is_root_module_prefix && tokens[i + 1].kind == TokenKind::PathSep {
            match &tokens[i + 2].kind {
                TokenKind::Ident(target) => {
                    if target != current_module && known_modules.contains(target) {
                        deps.insert(target.clone());
                    }
                    i += 3;
                    continue;
                }
                TokenKind::Punct('{') => {
                    if let Some(close) = find_matching_delim(tokens, i + 2, '{', '}') {
                        for part in split_top_level_commas(&tokens[i + 3..close]) {
                            if let Some(first) = part.first().and_then(Token::ident) {
                                if first != current_module && known_modules.contains(first) {
                                    deps.insert(first.to_string());
                                }
                            }
                        }
                        i = close + 1;
                        continue;
                    }
                }
                _ => {}
            }
        }
        i += 1;
    }

    deps
}

fn tarjan_scc(graph: &BTreeMap<String, BTreeSet<String>>) -> Vec<Vec<String>> {
    struct State<'a> {
        graph: &'a BTreeMap<String, BTreeSet<String>>,
        next_index: usize,
        indices: BTreeMap<String, usize>,
        lowlinks: BTreeMap<String, usize>,
        stack: Vec<String>,
        on_stack: BTreeSet<String>,
        sccs: Vec<Vec<String>>,
    }

    fn strong_connect(node: &str, state: &mut State<'_>) {
        let index = state.next_index;
        state.next_index += 1;
        state.indices.insert(node.to_string(), index);
        state.lowlinks.insert(node.to_string(), index);
        state.stack.push(node.to_string());
        state.on_stack.insert(node.to_string());

        if let Some(neighbors) = state.graph.get(node) {
            for neighbor in neighbors {
                if !state.indices.contains_key(neighbor) {
                    strong_connect(neighbor, state);
                    let neighbor_low = state.lowlinks[neighbor];
                    let node_low = state.lowlinks.get_mut(node).unwrap();
                    if neighbor_low < *node_low {
                        *node_low = neighbor_low;
                    }
                } else if state.on_stack.contains(neighbor) {
                    let neighbor_idx = state.indices[neighbor];
                    let node_low = state.lowlinks.get_mut(node).unwrap();
                    if neighbor_idx < *node_low {
                        *node_low = neighbor_idx;
                    }
                }
            }
        }

        if state.lowlinks[node] == state.indices[node] {
            let mut component = Vec::new();
            while let Some(member) = state.stack.pop() {
                state.on_stack.remove(&member);
                let is_root = member == node;
                component.push(member);
                if is_root {
                    break;
                }
            }
            component.sort();
            state.sccs.push(component);
        }
    }

    let mut state = State {
        graph,
        next_index: 0,
        indices: BTreeMap::new(),
        lowlinks: BTreeMap::new(),
        stack: Vec::new(),
        on_stack: BTreeSet::new(),
        sccs: Vec::new(),
    };

    for node in graph.keys() {
        if !state.indices.contains_key(node) {
            strong_connect(node, &mut state);
        }
    }

    state.sccs.sort();
    state.sccs
}

fn format_path_at(tokens: &[Token], start: usize) -> String {
    let mut path = tokens[start].ident().unwrap_or_default().to_string();
    let mut j = start;
    while j + 2 < tokens.len() && tokens[j + 1].kind == TokenKind::PathSep {
        if let Some(seg) = tokens[j + 2].ident() {
            path.push_str("::");
            path.push_str(seg);
            j += 2;
        } else {
            path.push_str("::");
            break;
        }
    }
    path
}

/// Whether an identifier token can legitimately precede `::` as a path segment
/// (as opposed to a Rust keyword such as `use`, `return`, `impl`, or `dyn`
/// followed by a root-anchored `::crate` path).
fn is_path_prefix_ident(ident: &str) -> bool {
    !matches!(
        ident,
        "as" | "async"
            | "await"
            | "break"
            | "const"
            | "continue"
            | "dyn"
            | "else"
            | "enum"
            | "extern"
            | "false"
            | "fn"
            | "for"
            | "gen"
            | "if"
            | "impl"
            | "in"
            | "let"
            | "loop"
            | "match"
            | "mod"
            | "move"
            | "mut"
            | "pub"
            | "ref"
            | "return"
            | "static"
            | "struct"
            | "trait"
            | "true"
            | "try"
            | "type"
            | "unsafe"
            | "use"
            | "where"
            | "while"
            | "yield"
    )
}

fn find_forbidden_crate_refs(tokens: &[Token]) -> Vec<(usize, String)> {
    let mut hits = Vec::new();
    for i in 0..tokens.len() {
        let Some(ident) = tokens[i].ident() else {
            continue;
        };
        if !FORBIDDEN_IMAP_CRATES.contains(&ident) {
            continue;
        }

        // Match `<crate>::...` and `::<crate>::...` (excluding `<ident>::<crate>::` submodule paths)
        let preceded_by_ident_path = i >= 2
            && tokens[i - 1].kind == TokenKind::PathSep
            && tokens[i - 2].ident().is_some_and(is_path_prefix_ident);
        let preceded_by_dot = i >= 1 && tokens[i - 1].is_punct('.');
        let followed_by_path_sep = i + 1 < tokens.len() && tokens[i + 1].kind == TokenKind::PathSep;

        if followed_by_path_sep && !preceded_by_ident_path && !preceded_by_dot {
            hits.push((tokens[i].line, format_path_at(tokens, i)));
            continue;
        }

        // Also catch `use <crate>;`, `use ::<crate>;`, `use <crate> as ...;`, `extern crate <crate>;`
        let preceded_by_use = (i >= 1 && tokens[i - 1].is_ident("use"))
            || (i >= 2
                && tokens[i - 1].kind == TokenKind::PathSep
                && tokens[i - 2].is_ident("use"));
        let preceded_by_extern_crate =
            i >= 2 && tokens[i - 2].is_ident("extern") && tokens[i - 1].is_ident("crate");
        if preceded_by_use || preceded_by_extern_crate {
            hits.push((tokens[i].line, ident.to_string()));
        }
    }
    hits
}

/// Collect module-level identifiers imported from `imap`, `imap_proto`, or `native_tls`
/// (e.g. `use imap::Session;` -> `"Session" => "imap"`).
fn collect_top_level_forbidden_imports(tokens: &[Token]) -> BTreeMap<String, String> {
    let mut imported = BTreeMap::new();
    let mut brace_depth = 0usize;
    let mut i = 0;

    while i < tokens.len() {
        match tokens[i].kind {
            TokenKind::Punct('{') => brace_depth += 1,
            TokenKind::Punct('}') => brace_depth = brace_depth.saturating_sub(1),
            TokenKind::Ident(ref kw) if kw == "use" && brace_depth == 0 => {
                let start = i + 1;
                let mut end = start;
                let mut inner_brace = 0usize;
                while end < tokens.len() {
                    match tokens[end].kind {
                        TokenKind::Punct('{') => inner_brace += 1,
                        TokenKind::Punct('}') => inner_brace = inner_brace.saturating_sub(1),
                        TokenKind::Punct(';') if inner_brace == 0 => break,
                        _ => {}
                    }
                    end += 1;
                }
                let use_tree = &tokens[start..end];
                let tree_start = usize::from(
                    use_tree
                        .first()
                        .is_some_and(|tok| tok.kind == TokenKind::PathSep),
                );
                if let Some(root) = use_tree.get(tree_start).and_then(Token::ident) {
                    if FORBIDDEN_IMAP_CRATES.contains(&root) {
                        extract_use_tree_bindings(
                            &use_tree[tree_start..],
                            None,
                            root,
                            &mut imported,
                        );
                    }
                }
                i = (end + 1).min(tokens.len());
                continue;
            }
            _ => {}
        }
        i += 1;
    }

    imported
}

fn extract_use_tree_bindings(
    tree: &[Token],
    parent_segment: Option<&str>,
    crate_name: &str,
    out: &mut BTreeMap<String, String>,
) {
    if tree.is_empty() {
        return;
    }

    // Handle `{ ... }` group at the end of a path prefix (e.g. `imap::types::{Flag, Fetch as F}`)
    if let Some(open_pos) = tree.iter().position(|tok| tok.is_punct('{')) {
        if let Some(close_pos) = find_matching_delim(tree, open_pos, '{', '}') {
            let prefix_segment = tree[..open_pos]
                .iter()
                .rev()
                .find_map(Token::ident)
                .or(parent_segment);
            for part in split_top_level_commas(&tree[open_pos + 1..close_pos]) {
                extract_use_tree_bindings(part, prefix_segment, crate_name, out);
            }
            return;
        }
    }

    // Handle `... as Alias`
    if let Some(as_pos) = tree.iter().position(|tok| tok.is_ident("as")) {
        if let Some(alias) = tree.get(as_pos + 1).and_then(Token::ident) {
            if alias != "_" {
                out.insert(alias.to_string(), crate_name.to_string());
            }
        }
        return;
    }

    // Handle `self` or leaf identifier (ignore glob `*`)
    if let Some(last) = tree.last() {
        if last.is_ident("self") {
            if let Some(seg) = parent_segment {
                out.insert(seg.to_string(), crate_name.to_string());
            }
        } else if let Some(ident) = last.ident() {
            out.insert(ident.to_string(), crate_name.to_string());
        }
    }
}

fn check_public_tokens_for_leaks(
    sig_tokens: &[Token],
    imported_forbidden: &BTreeMap<String, String>,
    context: &str,
    item_name_offset: Option<usize>,
    violations: &mut Vec<String>,
) {
    for (idx, tok) in sig_tokens.iter().enumerate() {
        let Some(ident) = tok.ident() else {
            continue;
        };

        let prev = idx.checked_sub(1).map(|p| &sig_tokens[p]);
        let prev_prev = idx.checked_sub(2).map(|p| &sig_tokens[p]);
        let next = sig_tokens.get(idx + 1);

        let preceded_by_ident_path = prev.is_some_and(|t| t.kind == TokenKind::PathSep)
            && prev_prev
                .and_then(Token::ident)
                .is_some_and(is_path_prefix_ident);
        let preceded_by_dot = prev.is_some_and(|t| t.is_punct('.'));
        let followed_by_path_sep = next.is_some_and(|t| t.kind == TokenKind::PathSep);
        let preceded_by_use = prev.is_some_and(|t| t.is_ident("use"))
            || (prev.is_some_and(|t| t.kind == TokenKind::PathSep)
                && prev_prev.is_some_and(|t| t.is_ident("use")));

        // Qualified `imap::`, `::imap::`, `imap_proto::`, or `native_tls::`
        if FORBIDDEN_IMAP_CRATES.contains(&ident)
            && !preceded_by_ident_path
            && !preceded_by_dot
            && (followed_by_path_sep || preceded_by_use)
        {
            let path = format_path_at(sig_tokens, idx);
            violations.push(format!(
                "src/connection.rs:{} ({context}): exposes `{path}`",
                tok.line
            ));
            continue;
        }

        // Unqualified imported type/alias from `imap`, `imap_proto`, or `native_tls`
        if Some(idx) != item_name_offset
            && !preceded_by_dot
            && !prev.is_some_and(|t| t.kind == TokenKind::PathSep)
            && !next.is_some_and(|t| t.is_punct(':'))
        {
            if let Some(origin_crate) = imported_forbidden.get(ident) {
                violations.push(format!(
                    "src/connection.rs:{} ({context}): exposes `{ident}` (imported from `{origin_crate}`)",
                    tok.line
                ));
            }
        }
    }
}

fn scan_items_for_public_leaks(
    tokens: &[Token],
    imported_forbidden: &BTreeMap<String, String>,
    assume_public: bool,
    violations: &mut Vec<String>,
) {
    let mut i = 0;

    while i < tokens.len() {
        // Skip outer/inner attributes
        if tokens[i].is_punct('#') {
            let bracket_pos = if i + 1 < tokens.len() && tokens[i + 1].is_punct('!') {
                i + 2
            } else {
                i + 1
            };
            if let Some(close) = find_matching_delim(tokens, bracket_pos, '[', ']') {
                i = close + 1;
                continue;
            }
        }

        let item_start = i;
        let is_public = if tokens[i].is_ident("pub") {
            let restricted = i + 1 < tokens.len() && tokens[i + 1].is_punct('(');
            i = skip_visibility(tokens, i);
            !restricted
        } else {
            assume_public
        };

        i = skip_item_modifiers(tokens, i);
        if i >= tokens.len() {
            break;
        }

        let Some(keyword) = tokens[i].ident() else {
            i = skip_rust_item(tokens, item_start).max(i + 1);
            continue;
        };

        match keyword {
            "fn" => {
                let name = tokens.get(i + 1).and_then(Token::ident).unwrap_or("<fn>");
                let name_offset = i + 1 - item_start;
                let sig_end = find_top_level_stop(tokens, i + 1, &['{', ';']);
                if is_public {
                    check_public_tokens_for_leaks(
                        &tokens[item_start..sig_end],
                        imported_forbidden,
                        &format!("pub fn {name}"),
                        Some(name_offset),
                        violations,
                    );
                }
                i = if sig_end < tokens.len() && tokens[sig_end].is_punct('{') {
                    find_matching_delim(tokens, sig_end, '{', '}')
                        .map_or(tokens.len(), |close| close + 1)
                } else {
                    (sig_end + 1).min(tokens.len())
                };
            }
            "type" => {
                let name = tokens.get(i + 1).and_then(Token::ident).unwrap_or("<type>");
                let name_offset = i + 1 - item_start;
                let end = find_top_level_stop(tokens, i + 1, &[';']);
                if is_public {
                    check_public_tokens_for_leaks(
                        &tokens[item_start..end],
                        imported_forbidden,
                        &format!("pub type {name}"),
                        Some(name_offset),
                        violations,
                    );
                }
                i = (end + 1).min(tokens.len());
            }
            "use" => {
                let end = find_top_level_stop(tokens, i + 1, &[';']);
                if is_public {
                    check_public_tokens_for_leaks(
                        &tokens[item_start..end],
                        imported_forbidden,
                        "pub use",
                        None,
                        violations,
                    );
                }
                i = (end + 1).min(tokens.len());
            }
            "const" | "static" => {
                let name = tokens.get(i + 1).and_then(Token::ident).unwrap_or(keyword);
                let name_offset = i + 1 - item_start;
                let sig_end = find_top_level_stop(tokens, i + 1, &['=', ';']);
                if is_public {
                    check_public_tokens_for_leaks(
                        &tokens[item_start..sig_end],
                        imported_forbidden,
                        &format!("pub {keyword} {name}"),
                        Some(name_offset),
                        violations,
                    );
                }
                let item_end = find_top_level_stop(tokens, sig_end, &[';']);
                i = (item_end + 1).min(tokens.len());
            }
            "struct" => {
                let name = tokens
                    .get(i + 1)
                    .and_then(Token::ident)
                    .unwrap_or("<struct>");
                let name_offset = i + 1 - item_start;
                let header_end = find_top_level_stop(tokens, i + 1, &['{', '(', ';']);
                if is_public {
                    check_public_tokens_for_leaks(
                        &tokens[item_start..header_end],
                        imported_forbidden,
                        &format!("pub struct {name}"),
                        Some(name_offset),
                        violations,
                    );
                }
                if header_end < tokens.len() && tokens[header_end].is_punct('{') {
                    if let Some(close) = find_matching_delim(tokens, header_end, '{', '}') {
                        if is_public {
                            check_struct_fields_for_leaks(
                                &tokens[header_end + 1..close],
                                name,
                                imported_forbidden,
                                violations,
                            );
                        }
                        i = close + 1;
                    } else {
                        i = tokens.len();
                    }
                } else if header_end < tokens.len() && tokens[header_end].is_punct('(') {
                    if let Some(close) = find_matching_delim(tokens, header_end, '(', ')') {
                        if is_public {
                            check_struct_fields_for_leaks(
                                &tokens[header_end + 1..close],
                                name,
                                imported_forbidden,
                                violations,
                            );
                        }
                        let semi = find_top_level_stop(tokens, close + 1, &[';']);
                        if is_public {
                            check_public_tokens_for_leaks(
                                &tokens[close + 1..semi],
                                imported_forbidden,
                                &format!("pub struct {name}"),
                                None,
                                violations,
                            );
                        }
                        i = (semi + 1).min(tokens.len());
                    } else {
                        i = tokens.len();
                    }
                } else {
                    i = (header_end + 1).min(tokens.len());
                }
            }
            "enum" => {
                let name = tokens.get(i + 1).and_then(Token::ident).unwrap_or("<enum>");
                let name_offset = i + 1 - item_start;
                let header_end = find_top_level_stop(tokens, i + 1, &['{', ';']);
                if header_end < tokens.len() && tokens[header_end].is_punct('{') {
                    if let Some(close) = find_matching_delim(tokens, header_end, '{', '}') {
                        if is_public {
                            check_public_tokens_for_leaks(
                                &tokens[item_start..close],
                                imported_forbidden,
                                &format!("pub enum {name}"),
                                Some(name_offset),
                                violations,
                            );
                        }
                        i = close + 1;
                    } else {
                        i = tokens.len();
                    }
                } else {
                    i = (header_end + 1).min(tokens.len());
                }
            }
            "trait" => {
                let name = tokens
                    .get(i + 1)
                    .and_then(Token::ident)
                    .unwrap_or("<trait>");
                let name_offset = i + 1 - item_start;
                let header_end = find_top_level_stop(tokens, i + 1, &['{', ';']);
                if is_public {
                    check_public_tokens_for_leaks(
                        &tokens[item_start..header_end],
                        imported_forbidden,
                        &format!("pub trait {name}"),
                        Some(name_offset),
                        violations,
                    );
                }
                if header_end < tokens.len() && tokens[header_end].is_punct('{') {
                    if let Some(close) = find_matching_delim(tokens, header_end, '{', '}') {
                        if is_public {
                            scan_items_for_public_leaks(
                                &tokens[header_end + 1..close],
                                imported_forbidden,
                                true,
                                violations,
                            );
                        }
                        i = close + 1;
                    } else {
                        i = tokens.len();
                    }
                } else {
                    i = (header_end + 1).min(tokens.len());
                }
            }
            "impl" => {
                let body_start = find_top_level_stop(tokens, i + 1, &['{', ';']);
                let header = &tokens[item_start..body_start];
                let is_trait_impl = has_top_level_ident(header, "for");
                if is_trait_impl {
                    check_public_tokens_for_leaks(
                        header,
                        imported_forbidden,
                        "trait impl",
                        None,
                        violations,
                    );
                }
                if body_start < tokens.len() && tokens[body_start].is_punct('{') {
                    if let Some(close) = find_matching_delim(tokens, body_start, '{', '}') {
                        let body_tokens = &tokens[body_start + 1..close];
                        let before = violations.len();
                        scan_items_for_public_leaks(
                            body_tokens,
                            imported_forbidden,
                            is_trait_impl,
                            violations,
                        );
                        // If an inherent impl has public items, also verify its header
                        // (e.g. generic bounds or `where` clauses) does not leak protocol types.
                        if !is_trait_impl
                            && (violations.len() > before || has_top_level_pub(body_tokens))
                        {
                            check_public_tokens_for_leaks(
                                header,
                                imported_forbidden,
                                "pub impl header",
                                None,
                                violations,
                            );
                        }
                        i = close + 1;
                    } else {
                        i = tokens.len();
                    }
                } else {
                    i = (body_start + 1).min(tokens.len());
                }
            }
            "mod" => {
                let body_start = find_top_level_stop(tokens, i + 1, &['{', ';']);
                if body_start < tokens.len() && tokens[body_start].is_punct('{') {
                    if let Some(close) = find_matching_delim(tokens, body_start, '{', '}') {
                        if is_public {
                            scan_items_for_public_leaks(
                                &tokens[body_start + 1..close],
                                imported_forbidden,
                                false,
                                violations,
                            );
                        }
                        i = close + 1;
                    } else {
                        i = tokens.len();
                    }
                } else {
                    i = (body_start + 1).min(tokens.len());
                }
            }
            _ => {
                i = skip_rust_item(tokens, item_start).max(i + 1);
            }
        }
    }
}

fn check_struct_fields_for_leaks(
    fields_tokens: &[Token],
    struct_name: &str,
    imported_forbidden: &BTreeMap<String, String>,
    violations: &mut Vec<String>,
) {
    for part in split_top_level_commas(fields_tokens) {
        let mut idx = 0;
        while idx + 1 < part.len() && part[idx].is_punct('#') && part[idx + 1].is_punct('[') {
            if let Some(close) = find_matching_delim(part, idx + 1, '[', ']') {
                idx = close + 1;
            } else {
                break;
            }
        }
        if idx < part.len()
            && part[idx].is_ident("pub")
            && !(idx + 1 < part.len() && part[idx + 1].is_punct('('))
        {
            check_public_tokens_for_leaks(
                &part[idx..],
                imported_forbidden,
                &format!("pub field of {struct_name}"),
                None,
                violations,
            );
        }
    }
}

fn find_top_level_stop(tokens: &[Token], start: usize, stops: &[char]) -> usize {
    let mut paren = 0usize;
    let mut bracket = 0usize;
    let mut brace = 0usize;
    let mut i = start;

    while i < tokens.len() {
        if paren == 0 && bracket == 0 && brace == 0 {
            if let TokenKind::Punct(ch) = tokens[i].kind {
                if stops.contains(&ch) {
                    return i;
                }
            }
        }
        match tokens[i].kind {
            TokenKind::Punct('(') => paren += 1,
            TokenKind::Punct(')') => paren = paren.saturating_sub(1),
            TokenKind::Punct('[') => bracket += 1,
            TokenKind::Punct(']') => bracket = bracket.saturating_sub(1),
            TokenKind::Punct('{') => brace += 1,
            TokenKind::Punct('}') => brace = brace.saturating_sub(1),
            _ => {}
        }
        i += 1;
    }

    tokens.len()
}

fn has_top_level_ident(tokens: &[Token], needle: &str) -> bool {
    let mut paren = 0usize;
    let mut bracket = 0usize;
    let mut brace = 0usize;
    let mut angle = 0usize;

    for tok in tokens {
        if paren == 0 && bracket == 0 && brace == 0 && angle == 0 && tok.is_ident(needle) {
            return true;
        }
        match tok.kind {
            TokenKind::Punct('(') => paren += 1,
            TokenKind::Punct(')') => paren = paren.saturating_sub(1),
            TokenKind::Punct('[') => bracket += 1,
            TokenKind::Punct(']') => bracket = bracket.saturating_sub(1),
            TokenKind::Punct('{') => brace += 1,
            TokenKind::Punct('}') => brace = brace.saturating_sub(1),
            TokenKind::Punct('<') => angle += 1,
            TokenKind::Punct('>') => angle = angle.saturating_sub(1),
            _ => {}
        }
    }
    false
}

fn has_top_level_pub(tokens: &[Token]) -> bool {
    let mut paren = 0usize;
    let mut bracket = 0usize;
    let mut brace = 0usize;

    for (idx, tok) in tokens.iter().enumerate() {
        if paren == 0
            && bracket == 0
            && brace == 0
            && tok.is_ident("pub")
            && !tokens.get(idx + 1).is_some_and(|next| next.is_punct('('))
        {
            return true;
        }
        match tok.kind {
            TokenKind::Punct('(') => paren += 1,
            TokenKind::Punct(')') => paren = paren.saturating_sub(1),
            TokenKind::Punct('[') => bracket += 1,
            TokenKind::Punct(']') => bracket = bracket.saturating_sub(1),
            TokenKind::Punct('{') => brace += 1,
            TokenKind::Punct('}') => brace = brace.saturating_sub(1),
            _ => {}
        }
    }
    false
}

#[test]
fn production_module_graph_is_acyclic() {
    let files = read_src_files();
    let library_modules: Vec<_> = files
        .into_iter()
        .filter(|(stem, _, _)| stem != "lib" && stem != "main")
        .collect();
    let known_modules: BTreeSet<String> = library_modules
        .iter()
        .map(|(stem, _, _)| stem.clone())
        .collect();

    let mut graph: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for (stem, _, content) in &library_modules {
        let tokens = tokenize_rust(content);
        let prod_tokens = strip_cfg_test_items(&tokens);
        let deps = extract_crate_module_deps(&prod_tokens, stem, &known_modules);
        graph.insert(stem.clone(), deps);
    }

    let cycles: Vec<Vec<String>> = tarjan_scc(&graph)
        .into_iter()
        .filter(|component| component.len() > 1)
        .collect();

    if !cycles.is_empty() {
        let mut report = format!(
            "Production module graph contains {} cycle(s) (SCCs with size > 1):\n",
            cycles.len()
        );
        for component in &cycles {
            let member_set: BTreeSet<&str> = component.iter().map(String::as_str).collect();
            report.push_str(&format!("  - SCC [{}]:\n", component.join(", ")));
            for module in component {
                let internal_edges: Vec<&str> = graph[module]
                    .iter()
                    .map(String::as_str)
                    .filter(|dep| member_set.contains(dep))
                    .collect();
                report.push_str(&format!(
                    "      {module} -> {}\n",
                    internal_edges.join(", ")
                ));
            }
        }
        panic!("{report}");
    }
}

#[test]
fn imap_crates_confined_to_connection_module() {
    let mut violations = Vec::new();

    for (stem, _, content) in read_src_files() {
        if stem == "connection" {
            continue;
        }
        let tokens = tokenize_rust(content.as_str());
        let prod_tokens = strip_cfg_test_items(&tokens);
        for (line, reference) in find_forbidden_crate_refs(&prod_tokens) {
            violations.push(format!("src/{stem}.rs:{line}: {reference}"));
        }
    }

    assert!(
        violations.is_empty(),
        "Production references to imap/imap_proto/native_tls found outside src/connection.rs:\n  {}",
        violations.join("\n  ")
    );
}

#[test]
fn connection_public_api_does_not_leak_imap_or_tls_types() {
    let path = src_dir().join("connection.rs");
    let content = fs::read_to_string(&path)
        .unwrap_or_else(|err| panic!("failed to read {}: {err}", path.display()));
    let tokens = tokenize_rust(&content);
    let prod_tokens = strip_cfg_test_items(&tokens);
    let imported_forbidden = collect_top_level_forbidden_imports(&prod_tokens);

    let mut violations = Vec::new();
    scan_items_for_public_leaks(&prod_tokens, &imported_forbidden, false, &mut violations);

    assert!(
        violations.is_empty(),
        "Public API in src/connection.rs leaks imap/imap_proto/native_tls types:\n  {}",
        violations.join("\n  ")
    );
}

#[test]
fn architecture_scanner_catches_leading_colons_trait_impls_and_super_cycles() {
    // 1. Keyword-preceded root paths (`use ::imap`, `return ::imap`, `pub use ::imap`, `impl ::imap`)
    let sample_outside = tokenize_rust(
        r#"
        use ::imap::Session;
        use ::imap as raw_imap;
        fn f() {
            return ::imap_proto::Status::Ok;
        }
        "#,
    );
    let outside_hits = find_forbidden_crate_refs(&sample_outside);
    assert_eq!(
        outside_hits.len(),
        3,
        "expected 3 hits, got {outside_hits:?}"
    );

    let sample_conn = tokenize_rust(
        r#"
        use imap::Session;
        pub use ::imap::Session as S;
        pub fn takes(x: impl ::imap::Authenticator) {}
        impl From<imap::error::Error> for ImapSession {
            fn from(_: imap::error::Error) -> Self { todo!() }
        }
        impl std::ops::Deref for ImapSession {
            type Target = Session<std::net::TcpStream>;
            fn deref(&self) -> &Self::Target { todo!() }
        }
        "#,
    );
    let imported = collect_top_level_forbidden_imports(&sample_conn);
    let mut leaks = Vec::new();
    scan_items_for_public_leaks(&sample_conn, &imported, false, &mut leaks);
    assert!(
        leaks
            .iter()
            .any(|m| m.contains("pub use") && m.contains("imap")),
        "expected pub use ::imap leak: {leaks:?}"
    );
    assert!(
        leaks
            .iter()
            .any(|m| m.contains("pub fn takes") && m.contains("imap::Authenticator")),
        "expected impl ::imap::Authenticator leak: {leaks:?}"
    );
    assert!(
        leaks
            .iter()
            .any(|m| m.contains("trait impl") && m.contains("imap::error::Error")),
        "expected trait impl header leak: {leaks:?}"
    );
    assert!(
        leaks
            .iter()
            .any(|m| m.contains("pub type Target") && m.contains("Session")),
        "expected trait impl associated type leak: {leaks:?}"
    );

    // 2. Sibling dependencies via `super::`
    let known: BTreeSet<String> = ["draft", "search", "read"]
        .into_iter()
        .map(str::to_string)
        .collect();
    let sample_super = tokenize_rust(
        r#"
        use super::draft::DraftMailboxSession;
        use super::{read, search::same_mailbox};
        "#,
    );
    let deps = extract_crate_module_deps(&sample_super, "connection", &known);
    assert_eq!(deps, known);

    // 3. Multi-argument generic struct fields (`Result<u32, imap::Error>`, `HashMap<String, Session<TcpStream>>`)
    let sample_generics = tokenize_rust(
        r#"
        use imap::Session;
        pub struct Exposed {
            pub res: std::result::Result<u32, imap::Error>,
            pub map: std::collections::HashMap<String, Session<std::net::TcpStream>>,
        }
        "#,
    );
    let gen_imported = collect_top_level_forbidden_imports(&sample_generics);
    let mut gen_leaks = Vec::new();
    scan_items_for_public_leaks(&sample_generics, &gen_imported, false, &mut gen_leaks);
    assert!(
        gen_leaks.iter().any(|m| m.contains("imap::Error")),
        "expected generic field imap::Error leak: {gen_leaks:?}"
    );
    assert!(
        gen_leaks.iter().any(|m| m.contains("Session")),
        "expected generic field Session leak: {gen_leaks:?}"
    );

    // 4. Block-scoped inner `#![cfg(test)]` strips only its enclosing block, not later production items.
    let sample_inner_cfg = tokenize_rust(
        r#"
        mod test_helpers {
            #![cfg(test)]
            use imap::Session;
            fn helper() { let _ = { 1 }; }
        }
        use imap::error::Error;
        "#,
    );
    let prod_after_inner = strip_cfg_test_items(&sample_inner_cfg);
    let inner_hits = find_forbidden_crate_refs(&prod_after_inner);
    assert_eq!(
        inner_hits.len(),
        1,
        "expected only trailing prod hit: {inner_hits:?}"
    );
    assert!(inner_hits[0].1.starts_with("imap::error"));
}
