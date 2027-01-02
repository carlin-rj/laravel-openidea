use crate::php::{Kind, Token, tokenize};

const SINGLE: [&str; 16] = [
    "find",
    "findOrFail",
    "findOrNew",
    "first",
    "firstOrFail",
    "firstOrNew",
    "firstOrCreate",
    "firstWhere",
    "sole",
    "create",
    "forceCreate",
    "make",
    "updateOrCreate",
    "findSole",
    "fresh",
    "replicate",
];
const MANY: [&str; 9] = [
    "get",
    "all",
    "paginate",
    "simplePaginate",
    "cursorPaginate",
    "lazy",
    "cursor",
    "findMany",
    "hydrate",
];
const USER_CALLS: [&str; 5] = [
    "auth()->user()",
    "Auth::user()",
    "$request->user()",
    "request()->user()",
    "$this->user()",
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Base {
    Var(String),
    This,
    AuthUser,
    Static(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Access {
    pub base: Base,
    pub path: Vec<String>,
    pub start: usize,
    pub end: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Origin {
    Class {
        name: String,
        many: bool,
    },
    Chain {
        base: Base,
        path: Vec<String>,
        element: bool,
    },
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn word_before(text: &str, end: usize) -> usize {
    text[..end]
        .char_indices()
        .rev()
        .find(|(_, c)| !is_word(*c))
        .map_or(0, |(i, c)| i + c.len_utf8())
}

fn arrow_before(text: &str, at: usize) -> Option<usize> {
    let before = &text[..at];
    before
        .strip_suffix("?->")
        .or_else(|| before.strip_suffix("->"))
        .map(str::len)
}

pub fn access_at(text: &str, cursor: usize, whole_word: bool) -> Option<Access> {
    let cursor = cursor.min(text.len());
    if !text.is_char_boundary(cursor) {
        return None;
    }
    let start = word_before(text, cursor);
    let end = if whole_word {
        text[cursor..]
            .char_indices()
            .find(|(_, c)| !is_word(*c))
            .map_or(text.len(), |(i, _)| cursor + i)
    } else {
        cursor
    };
    if whole_word && start == end {
        return None;
    }
    let Some(mut at) = arrow_before(text, start) else {
        return Some(Access {
            base: Base::Static(static_class(text, start)?),
            path: Vec::new(),
            start,
            end,
        });
    };
    let mut path = Vec::new();
    loop {
        let line_start = text[..at].rfind('\n').map_or(0, |i| i + 1);
        let head = &text[line_start..at];
        if let Some(call) = USER_CALLS.iter().find(|c| head.ends_with(*c)) {
            let before = head.len() - call.len();
            let ok = before == 0
                || !head[..before]
                    .chars()
                    .next_back()
                    .is_some_and(|c| is_word(c) || c == '$' || c == '>' || c == ':');
            if ok || call.starts_with('$') {
                path.reverse();
                return Some(Access {
                    base: Base::AuthUser,
                    path,
                    start,
                    end,
                });
            }
        }
        let mut s = word_before(text, at);
        let mut word = text[s..at].to_owned();
        if s == at {
            let open = open_paren(text, at)?;
            s = word_before(text, open);
            if s == open || text[..s].ends_with('$') {
                return None;
            }
            word = format!("{}()", &text[s..open]);
        }
        if s > 0 && text[..s].ends_with('$') {
            path.reverse();
            let base = if word == "this" {
                Base::This
            } else {
                Base::Var(word.to_owned())
            };
            return Some(Access {
                base,
                path,
                start,
                end,
            });
        }
        let call = word.ends_with("()");
        path.push(word);
        if let Some(next) = arrow_before(text, s) {
            at = next;
            continue;
        }
        if !call {
            return None;
        }
        path.reverse();
        return Some(Access {
            base: Base::Static(static_class(text, s)?),
            path,
            start,
            end,
        });
    }
}

fn static_class(text: &str, at: usize) -> Option<String> {
    let before = text[..at].strip_suffix("::")?;
    let start = before
        .char_indices()
        .rev()
        .find(|(_, c)| !is_word(*c) && *c != '\\')
        .map_or(0, |(i, c)| i + c.len_utf8());
    let class = before[start..].rsplit('\\').next()?;
    (!class.is_empty() && !class.starts_with(|c: char| c.is_ascii_digit()))
        .then(|| class.to_owned())
}

fn open_paren(text: &str, close_end: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    if close_end == 0 || bytes[close_end - 1] != b')' {
        return None;
    }
    let floor = close_end.saturating_sub(4000);
    let mut depth = 0usize;
    let mut i = close_end;
    while i > floor {
        i -= 1;
        match bytes[i] {
            b')' => depth += 1,
            b'(' => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
            }
            q @ (b'\'' | b'"') => {
                while i > floor {
                    i -= 1;
                    if bytes[i] == q && (i == 0 || bytes[i - 1] != b'\\') {
                        break;
                    }
                }
            }
            _ => {}
        }
    }
    None
}

fn scope_start(text: &str, cursor: usize) -> usize {
    let before = &text[..cursor];
    let mut i = before.len();
    while let Some(found) = before[..i].rfind("function") {
        let ok_before = found == 0 || !is_word(before[..found].chars().next_back().unwrap_or(' '));
        let ok_after = !before[found + 8..].chars().next().is_some_and(is_word);
        if ok_before && ok_after {
            return found;
        }
        i = found;
    }
    0
}

fn ident(tokens: &[Token], i: usize) -> Option<&str> {
    match &tokens.get(i)?.kind {
        Kind::Ident(s) => Some(s.as_str()),
        _ => None,
    }
}

fn short(name: &str) -> String {
    name.trim_start_matches('?')
        .rsplit('\\')
        .next()
        .unwrap_or(name)
        .to_owned()
}

fn chain_from(tokens: &[Token], mut i: usize, end: usize) -> Option<(Base, Vec<String>)> {
    let base = match &tokens.get(i)?.kind {
        Kind::Var(v) if v == "this" => Base::This,
        Kind::Var(v) => Base::Var(v.clone()),
        _ => return None,
    };
    let mut path = Vec::new();
    i += 1;
    while i < end {
        if tokens[i].kind != Kind::ObjectOp {
            return None;
        }
        path.push(ident(tokens, i + 1)?.to_owned());
        i += 2;
    }
    Some((base, path))
}

fn statement_origin(tokens: &[Token], from: usize, end: usize) -> Option<Origin> {
    let first = tokens.get(from)?;
    if ident(tokens, from) == Some("new") {
        return Some(Origin::Class {
            name: short(ident(tokens, from + 1)?),
            many: false,
        });
    }
    if let Kind::Ident(class) = &first.kind
        && tokens.get(from + 1).map(|t| &t.kind) == Some(&Kind::DoubleColon)
    {
        let mut last = None;
        let mut depth = 0i32;
        for k in from + 2..end {
            match tokens[k].kind {
                Kind::Open(_) => depth += 1,
                Kind::Close(_) => depth -= 1,
                _ => {}
            }
            if depth == 0
                && let Some(name) = ident(tokens, k)
                && tokens.get(k + 1).map(|t| &t.kind) == Some(&Kind::Open('('))
                && matches!(
                    tokens.get(k - 1).map(|t| &t.kind),
                    Some(Kind::ObjectOp | Kind::DoubleColon)
                )
            {
                last = Some(name);
            }
        }
        let last = last?;
        let many = if SINGLE.contains(&last) {
            false
        } else if MANY.contains(&last) {
            true
        } else {
            return None;
        };
        return Some(Origin::Class {
            name: short(class),
            many,
        });
    }
    let (base, path) = chain_from(tokens, from, end)?;
    Some(Origin::Chain {
        base,
        path,
        element: false,
    })
}

fn docblock(text: &str, var: &str) -> Option<String> {
    let needle = format!("${var}");
    let mut found = None;
    for line in text.lines() {
        let line = line.trim();
        let Some(rest) = line.find("@var ").map(|i| line[i + 5..].trim_start()) else {
            continue;
        };
        let mut parts = rest.split_whitespace();
        let (Some(class), Some(name)) = (parts.next(), parts.next()) else {
            continue;
        };
        if name == needle && !class.contains(['|', '[', '<']) {
            found = Some(short(class));
        }
    }
    found
}

pub fn origin(text: &str, cursor: usize, var: &str) -> Option<Origin> {
    let cursor = cursor.min(text.len());
    let scope = scope_start(text, cursor);
    let tokens = tokenize(text, scope, cursor);
    let mut found = None;
    let is_var = |t: &Token| matches!(&t.kind, Kind::Var(v) if v == var);
    for (i, t) in tokens.iter().enumerate() {
        if !is_var(t) {
            continue;
        }
        if let Some(class) = ident(&tokens, i.wrapping_sub(1)).filter(|c| {
            c.trim_start_matches(['?', '\\'])
                .chars()
                .next()
                .is_some_and(char::is_uppercase)
        }) && i > 0
        {
            found = Some(Origin::Class {
                name: short(class),
                many: false,
            });
            continue;
        }
        if tokens.get(i + 1).map(|t| &t.kind) == Some(&Kind::Assign) {
            let end = tokens[i + 2..]
                .iter()
                .position(|t| t.kind == Kind::Semicolon)
                .map_or(tokens.len(), |p| i + 2 + p);
            if let Some(o) = statement_origin(&tokens, i + 2, end) {
                found = Some(o);
            }
            continue;
        }
        if tokens.get(i + 1).map(|t| &t.kind) == Some(&Kind::DoubleArrow) {
            continue;
        }
        let as_at = if i >= 1 && ident(&tokens, i - 1) == Some("as") {
            Some(i - 1)
        } else if i >= 3
            && tokens[i - 1].kind == Kind::DoubleArrow
            && matches!(tokens[i - 2].kind, Kind::Var(_))
            && ident(&tokens, i - 3) == Some("as")
        {
            Some(i - 3)
        } else {
            None
        };
        let Some(as_at) = as_at else { continue };
        let Some(open) = tokens[..as_at]
            .iter()
            .rposition(|t| t.kind == Kind::Open('('))
        else {
            continue;
        };
        if open == 0 || ident(&tokens, open - 1) != Some("foreach") {
            continue;
        }
        if let Some((base, path)) = chain_from(&tokens, open + 1, as_at) {
            found = Some(Origin::Chain {
                base,
                path,
                element: true,
            });
        }
    }
    if let Some(class) = docblock(&text[scope..cursor], var) {
        return Some(Origin::Class {
            name: class,
            many: false,
        });
    }
    found
}

const RELATED_QUERIES: [&str; 9] = [
    "wherehas",
    "orwherehas",
    "wheredoesnthave",
    "orwheredoesnthave",
    "withwherehas",
    "has",
    "orhas",
    "doesnthave",
    "ordoesnthave",
];
const SAME_QUERIES: [&str; 7] = [
    "where",
    "orwhere",
    "wherenot",
    "orwherenot",
    "when",
    "unless",
    "tap",
];
const ELEMENT_CALLS: [&str; 20] = [
    "each",
    "map",
    "filter",
    "reject",
    "first",
    "last",
    "sortby",
    "sortbydesc",
    "every",
    "contains",
    "some",
    "flatmap",
    "groupby",
    "keyby",
    "partition",
    "sum",
    "mapwithkeys",
    "search",
    "unique",
    "doesntcontain",
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClosureParam {
    pub head: String,
    pub steps: Vec<String>,
    pub related: Option<String>,
    pub builder: bool,
    pub at: usize,
}

fn enclosing_open(tokens: &[Token], before: usize) -> Option<usize> {
    let mut depth = 0usize;
    for j in (0..before).rev() {
        match tokens[j].kind {
            Kind::Close(_) => depth += 1,
            Kind::Open(_) if depth == 0 => return Some(j),
            Kind::Open(_) => depth -= 1,
            _ => {}
        }
    }
    None
}

fn still_open(tokens: &[Token], open: usize, from: usize) -> bool {
    let mut depth = 0usize;
    for (j, t) in tokens.iter().enumerate().skip(open + 1) {
        match t.kind {
            Kind::Open(_) => depth += 1,
            Kind::Close(_) if depth == 0 => return false,
            Kind::Close(_) => depth -= 1,
            Kind::Comma if depth == 0 && j > from => return false,
            _ => {}
        }
    }
    true
}

fn param_index(tokens: &[Token], open: usize, var: &str) -> Option<usize> {
    let mut depth = 0usize;
    let mut index = 0;
    for t in &tokens[open + 1..] {
        match &t.kind {
            Kind::Open(_) => depth += 1,
            Kind::Close(_) if depth == 0 => return None,
            Kind::Close(_) => depth -= 1,
            Kind::Comma if depth == 0 => index += 1,
            Kind::Var(v) if depth == 0 && v == var => return Some(index),
            _ => {}
        }
    }
    None
}

pub fn closure_param(text: &str, cursor: usize, var: &str) -> Option<ClosureParam> {
    let cursor = cursor.min(text.len());
    let tokens = tokenize(text, 0, cursor);
    for k in (0..tokens.len()).rev() {
        let keyword = ident(&tokens, k)
            .is_some_and(|w| w.eq_ignore_ascii_case("fn") || w.eq_ignore_ascii_case("function"));
        if !keyword || tokens.get(k + 1).map(|t| &t.kind) != Some(&Kind::Open('(')) {
            continue;
        }
        let Some(param) = param_index(&tokens, k + 1, var) else {
            continue;
        };
        let Some(mut open) = enclosing_open(&tokens, k) else {
            continue;
        };
        let mut key = None;
        if tokens[open].kind == Kind::Open('[') {
            if !still_open(&tokens, open, k) {
                continue;
            }
            if k >= 2
                && tokens[k - 1].kind == Kind::DoubleArrow
                && let Kind::Str { value, .. } = &tokens[k - 2].kind
            {
                key = Some(value.clone());
            }
            let Some(outer) = enclosing_open(&tokens, open) else {
                continue;
            };
            open = outer;
        }
        if tokens[open].kind != Kind::Open('(') || !still_open(&tokens, open, k) {
            continue;
        }
        let Some(name) = ident(&tokens, open.wrapping_sub(1)).map(str::to_ascii_lowercase) else {
            continue;
        };
        let Some((head, steps)) = crate::php::chain(&tokens, open) else {
            continue;
        };
        let at = tokens[k].start;
        let (related, builder) = if let Some(key) = key {
            (Some(key), true)
        } else if RELATED_QUERIES.contains(&name.as_str()) {
            match &tokens.get(open + 1).map(|t| &t.kind) {
                Some(Kind::Str { value, .. }) if tokens[open + 2].start < tokens[k].start => {
                    (Some(value.clone()), true)
                }
                _ => continue,
            }
        } else if SAME_QUERIES.contains(&name.as_str()) {
            (None, true)
        } else if ELEMENT_CALLS.contains(&name.as_str()) {
            (None, false)
        } else {
            continue;
        };
        if param != 0 {
            continue;
        }
        return Some(ClosureParam {
            head,
            steps,
            related,
            builder,
            at,
        });
    }
    None
}

pub fn is_many(kind: &str) -> bool {
    matches!(
        kind,
        "hasMany"
            | "belongsToMany"
            | "morphMany"
            | "morphToMany"
            | "morphedByMany"
            | "hasManyThrough"
    )
}

pub fn word_span(text: &str, cursor: usize) -> Option<(usize, usize)> {
    let cursor = cursor.min(text.len());
    if !text.is_char_boundary(cursor) {
        return None;
    }
    let start = word_before(text, cursor);
    let end = text[cursor..]
        .char_indices()
        .find(|(_, c)| !is_word(*c))
        .map_or(text.len(), |(i, _)| cursor + i);
    (start < end).then_some((start, end))
}

pub fn scope_at(text: &str, cursor: usize) -> Option<String> {
    let cursor = cursor.min(text.len());
    if !text.is_char_boundary(cursor) {
        return None;
    }
    let start = word_before(text, cursor);
    let end = text[cursor..]
        .char_indices()
        .find(|(_, c)| !is_word(*c))
        .map_or(text.len(), |(i, _)| cursor + i);
    let word = &text[start..end];
    let before = text[..start].trim_end();
    if !before.ends_with("function")
        || before[..before.len() - 8]
            .chars()
            .next_back()
            .is_some_and(is_word)
    {
        return None;
    }
    if let Some(rest) = word.strip_prefix("scope")
        && rest.chars().next().is_some_and(char::is_uppercase)
    {
        let mut chars = rest.chars();
        let first = chars.next()?;
        return Some(first.to_lowercase().chain(chars).collect());
    }
    let header = &before[before.rfind(['{', '}', ';']).map_or(0, |i| i + 1)..];
    (header.contains("#[Scope]") || header.contains("#[Scope(")).then(|| word.to_owned())
}

pub fn scope_calls(text: &str, model: &str, name: &str) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut from = 0;
    while let Some(found) = text[from..].find(name) {
        let start = from + found;
        let end = start + name.len();
        from = end;
        let bounded = !text[..start].chars().next_back().is_some_and(is_word)
            && !text[end..].chars().next().is_some_and(is_word);
        if !bounded || !text[end..].trim_start().starts_with('(') {
            continue;
        }
        let before = text[..start].trim_end();
        let called = if before.ends_with("->") {
            true
        } else if let Some(class_end) = before.strip_suffix("::") {
            let class = &class_end[word_before(class_end, class_end.len())..];
            class == model || class == "static" || class == "self"
        } else {
            false
        };
        if called {
            out.push((start, end));
        }
    }
    out
}

fn parse_phpdoc_property_line(line: &str) -> Option<(String, String, usize, bool)> {
    let trimmed_start = line
        .find(|c: char| !c.is_whitespace())
        .unwrap_or(line.len());
    let body = &line[trimmed_start..];
    for tag in ["@property-read", "@property-write", "@property"] {
        if let Some(pos) = body.find(tag) {
            let after_idx = pos + tag.len();
            let after = &body[after_idx..];
            if !after.starts_with(|c: char| c.is_whitespace()) {
                continue;
            }
            let rest_trimmed = after.trim_start();
            let rest_offset = body.len() - rest_trimmed.len();
            let mut byte_in_rest = 0usize;
            while byte_in_rest < rest_trimmed.len() {
                let slice = &rest_trimmed[byte_in_rest..];
                let ws_len = slice
                    .find(|c: char| !c.is_whitespace())
                    .unwrap_or(slice.len());
                byte_in_rest += ws_len;
                if byte_in_rest >= rest_trimmed.len() {
                    break;
                }
                let tok_start = byte_in_rest;
                let tok_slice = &rest_trimmed[tok_start..];
                let tok_len = tok_slice
                    .find(char::is_whitespace)
                    .unwrap_or(tok_slice.len());
                let tok = &tok_slice[..tok_len];
                if let Some(name) = tok.strip_prefix('$')
                    && !name.is_empty()
                    && name.chars().all(is_word)
                {
                    let ty = rest_trimmed[..tok_start].trim();
                    let ty = if ty.is_empty() { "mixed" } else { ty };
                    let name_offset = trimmed_start + rest_offset + tok_start + 1;
                    return Some((
                        name.to_owned(),
                        ty.to_owned(),
                        name_offset,
                        tag == "@property",
                    ));
                }
                byte_in_rest += tok_len;
            }
            return None;
        }
    }
    None
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IdeHelperProp {
    pub name: String,
    pub ty: String,
    pub column: bool,
    pub range: openidea_plugin::Range,
}

#[derive(Clone, Debug, Default)]
pub struct IdeHelperIndex {
    by_fqn: std::collections::BTreeMap<String, Vec<IdeHelperProp>>,
    by_short: std::collections::BTreeMap<String, Vec<IdeHelperProp>>,
}

fn parse_ide_helper_class_name(trimmed: &str) -> Option<&str> {
    let mut rest = trimmed;
    loop {
        if let Some(word) = ["abstract", "final", "readonly"]
            .into_iter()
            .find(|w| rest.starts_with(w))
        {
            let after = &rest[word.len()..];
            if after.starts_with(|c: char| c.is_whitespace()) {
                rest = after.trim_start();
                continue;
            }
        }
        break;
    }
    let after_class = rest.strip_prefix("class")?;
    if !after_class.starts_with(|c: char| c.is_whitespace()) {
        return None;
    }
    let name_part = after_class.trim_start();
    let end = name_part
        .char_indices()
        .find(|(_, c)| !is_word(*c))
        .map_or(name_part.len(), |(i, _)| i);
    let name = &name_part[..end];
    (!name.is_empty()).then_some(name)
}

fn parse_ide_helper_namespace(trimmed: &str) -> Option<String> {
    let rest = trimmed.strip_prefix("namespace")?;
    let first = rest.chars().next()?;
    if !(first.is_whitespace() || first == '{' || first == ';') {
        return None;
    }
    let end = rest.find(['{', ';'])?;
    Some(rest[..end].trim().trim_start_matches('\\').to_owned())
}

impl IdeHelperIndex {
    pub fn parse(text: &str) -> Self {
        let mut index = Self::default();
        let mut cur_line = 0u32;
        let mut cur_ns = String::new();
        let mut in_doc = false;
        let mut doc_just_closed = false;
        let mut pending: Vec<IdeHelperProp> = Vec::new();

        let record_class =
            |index: &mut Self, cur_ns: &str, cls_name: &str, pending: &mut Vec<IdeHelperProp>| {
                if pending.is_empty() {
                    return;
                }
                let short = cls_name.strip_prefix("IdeHelper").unwrap_or(cls_name);
                let fqn = if cur_ns.is_empty() {
                    short.to_owned()
                } else {
                    format!("{cur_ns}\\{short}")
                };
                let props = std::mem::take(pending);
                let short_key = short.to_ascii_lowercase();
                index
                    .by_short
                    .entry(short_key)
                    .or_insert_with(|| props.clone());
                let fqn_entry = index.by_fqn.entry(fqn.to_ascii_lowercase()).or_default();
                for prop in props {
                    let lower = prop.name.to_ascii_lowercase();
                    if !fqn_entry
                        .iter()
                        .any(|p| p.name.to_ascii_lowercase() == lower)
                    {
                        fqn_entry.push(prop);
                    }
                }
            };

        let push_prop =
            |pending: &mut Vec<IdeHelperProp>, line: &str, line_base_byte: usize, cur_line: u32| {
                let slice = &line[line_base_byte..];
                let Some((name, ty, rel_off, column)) = parse_phpdoc_property_line(slice) else {
                    return;
                };
                let byte_in_line = line_base_byte + rel_off;
                let col_start: u32 = line[..byte_in_line]
                    .chars()
                    .map(|c| c.len_utf16() as u32)
                    .sum();
                let col_end = col_start + name.chars().map(|c| c.len_utf16() as u32).sum::<u32>();
                pending.push(IdeHelperProp {
                    name,
                    ty,
                    column,
                    range: openidea_plugin::Range::new(
                        openidea_plugin::Position::new(cur_line, col_start),
                        openidea_plugin::Position::new(cur_line, col_end),
                    ),
                });
            };

        for line in text.split_inclusive('\n') {
            let trimmed = line.trim();
            if !in_doc {
                if let Some(ns) = parse_ide_helper_namespace(trimmed) {
                    cur_ns = ns;
                    pending.clear();
                    doc_just_closed = false;
                } else if let Some(open_pos) = line.find("/**") {
                    pending.clear();
                    doc_just_closed = false;
                    let after_open = open_pos + 3;
                    if let Some(close_rel) = line[after_open..].find("*/") {
                        let doc_end = after_open + close_rel;
                        push_prop(&mut pending, &line[..doc_end], after_open, cur_line);
                        let tail = line[doc_end + 2..].trim();
                        if let Some(cls_name) = parse_ide_helper_class_name(tail) {
                            record_class(&mut index, &cur_ns, cls_name, &mut pending);
                            doc_just_closed = false;
                        } else {
                            doc_just_closed = true;
                        }
                    } else {
                        push_prop(&mut pending, line, after_open, cur_line);
                        in_doc = true;
                    }
                } else if doc_just_closed {
                    if trimmed.is_empty() || trimmed.starts_with("//") || trimmed.starts_with("#[")
                    {
                        doc_just_closed = true;
                    } else if let Some(cls_name) = parse_ide_helper_class_name(trimmed) {
                        record_class(&mut index, &cur_ns, cls_name, &mut pending);
                        doc_just_closed = false;
                    } else {
                        pending.clear();
                        doc_just_closed = false;
                    }
                }
            } else if let Some(close_pos) = line.find("*/") {
                push_prop(&mut pending, &line[..close_pos], 0, cur_line);
                in_doc = false;
                let tail = line[close_pos + 2..].trim();
                if let Some(cls_name) = parse_ide_helper_class_name(tail) {
                    record_class(&mut index, &cur_ns, cls_name, &mut pending);
                    doc_just_closed = false;
                } else {
                    doc_just_closed = true;
                }
            } else {
                push_prop(&mut pending, line, 0, cur_line);
            }
            cur_line += 1;
        }
        index
    }

    pub fn get(&self, fqn: &str, short: &str) -> &[IdeHelperProp] {
        let clean = fqn.trim_start_matches('\\');
        if clean.contains('\\')
            && let Some(props) = self.by_fqn.get(&clean.to_ascii_lowercase())
        {
            return props;
        }
        self.by_short
            .get(&short.to_ascii_lowercase())
            .map_or(&[], Vec::as_slice)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn access(text: &str) -> Option<(Base, Vec<String>, String)> {
        let cursor = text.find('|').unwrap();
        let text = text.replace('|', "");
        let a = access_at(&text, cursor, false)?;
        Some((a.base, a.path, text[a.start..a.end].to_owned()))
    }

    #[test]
    fn reads_member_accesses() {
        assert_eq!(
            access("$order->|"),
            Some((Base::Var("order".into()), vec![], String::new()))
        );
        assert_eq!(
            access("echo $order->user?->na|"),
            Some((Base::Var("order".into()), vec!["user".into()], "na".into()))
        );
        assert_eq!(
            access("$this->items->|"),
            Some((Base::This, vec!["items".into()], String::new()))
        );
        assert_eq!(
            access("auth()->user()->team->|"),
            Some((Base::AuthUser, vec!["team".into()], String::new()))
        );
        assert_eq!(
            access("$order->items()->first()->|"),
            Some((
                Base::Var("order".into()),
                vec!["items()".into(), "first()".into()],
                String::new()
            ))
        );
        assert_eq!(
            access("$order->items()->where('a)', fn ($q) => $q->x())->|"),
            Some((
                Base::Var("order".into()),
                vec!["items()".into(), "where()".into()],
                String::new()
            ))
        );
        assert_eq!(
            access("Product::where('x', 1)->latest()->|"),
            Some((
                Base::Static("Product".into()),
                vec!["where()".into(), "latest()".into()],
                String::new()
            ))
        );
        assert_eq!(
            access("\\App\\Models\\Product::pub|"),
            Some((Base::Static("Product".into()), vec![], "pub".into()))
        );
        assert_eq!(access("Product::CONST->|"), None);
        assert_eq!(access("$items()->|"), None);
        assert_eq!(
            access("Order::|"),
            Some((Base::Static("Order".into()), vec![], String::new()))
        );
    }

    #[test]
    fn whole_words_for_navigation() {
        let text = "$order->user->name;";
        let a = access_at(text, text.find("user").unwrap() + 2, true).unwrap();
        assert_eq!(
            (a.base, a.path, &text[a.start..a.end]),
            (Base::Var("order".into()), vec![], "user")
        );
    }

    #[test]
    fn infers_where_variables_come_from() {
        let text = "<?php\nclass C {\n    public function store(PlaceOrderRequest $request, ?Shop $shop)\n    {\n        $order = Order::create(['user_id' => $request->user()->id, 'total' => 0]);\n        $list = Order::query()->where('a', 1)->get();\n        $builder = Order::query()->where('a', 1);\n        $user = $order->user;\n        foreach ($order->items as $item) {}\n        foreach ($list as $key => $row) {}\n        /** @var \\App\\Models\\Product $product */\n        $product = app('x');\n        $fresh = new \\App\\Models\\Review();\n        |\n    }\n}\n";
        let cursor = text.find('|').unwrap();
        let text = text.replace('|', "");
        let class = |name: &str, many: bool| {
            Some(Origin::Class {
                name: name.into(),
                many,
            })
        };
        assert_eq!(origin(&text, cursor, "order"), class("Order", false));
        assert_eq!(origin(&text, cursor, "list"), class("Order", true));
        assert_eq!(origin(&text, cursor, "builder"), None);
        assert_eq!(origin(&text, cursor, "shop"), class("Shop", false));
        assert_eq!(
            origin(&text, cursor, "request"),
            class("PlaceOrderRequest", false)
        );
        assert_eq!(
            origin(&text, cursor, "user"),
            Some(Origin::Chain {
                base: Base::Var("order".into()),
                path: vec!["user".into()],
                element: false
            })
        );
        assert_eq!(
            origin(&text, cursor, "item"),
            Some(Origin::Chain {
                base: Base::Var("order".into()),
                path: vec!["items".into()],
                element: true
            })
        );
        assert_eq!(
            origin(&text, cursor, "row"),
            Some(Origin::Chain {
                base: Base::Var("list".into()),
                path: vec![],
                element: true
            })
        );
        assert_eq!(origin(&text, cursor, "product"), class("Product", false));
        assert_eq!(origin(&text, cursor, "fresh"), class("Review", false));
    }

    #[test]
    fn ide_helper_index_parses_namespaces_idehelper_prefix_and_utf16_ranges() {
        let helper = "<?php\nnamespace App\\Models {\n    /**\n     * @property int $id\n     * @property string $wrong_ns\n     */\n    class WorkOrder extends \\Eloquent {}\n}\nnamespace App\\Entities {\n    /**\n     * 中文注释说明\n     * @property int $id 主键\n     * @property-read string $content 内容\n     * @property-write int $wms_visible 可见性\n     */\n    final class WorkOrder extends \\Eloquent {}\n\n    #[AllowDynamicProperties]\n    /** @property string $status 状态 */\n    class IdeHelperOrder {}\n}\nnamespace App\\Legacy;\n/**\n * @property string $legacy_code\n */\nclass LegacyOrder {}\nnamespace {\n    /** @property string $global_col */\n    class GlobalModel {}\n}\n";
        let index = IdeHelperIndex::parse(helper);

        let entity_props = index.get("App\\Entities\\WorkOrder", "WorkOrder");
        assert_eq!(
            entity_props
                .iter()
                .map(|p| (p.name.as_str(), p.ty.as_str()))
                .collect::<Vec<_>>(),
            [("id", "int"), ("content", "string"), ("wms_visible", "int")]
        );
        let line11 = helper.lines().nth(11).unwrap();
        let expected_col: u32 = line11[..line11.find("id").unwrap()]
            .chars()
            .map(|c| c.len_utf16() as u32)
            .sum();
        assert_eq!(
            entity_props[0].range,
            openidea_plugin::Range::new(
                openidea_plugin::Position::new(11, expected_col),
                openidea_plugin::Position::new(11, expected_col + 2),
            )
        );
        let line12 = helper.lines().nth(12).unwrap();
        let expected_content_col: u32 = line12[..line12.find("content").unwrap()]
            .chars()
            .map(|c| c.len_utf16() as u32)
            .sum();
        assert_eq!(
            entity_props[1].range,
            openidea_plugin::Range::new(
                openidea_plugin::Position::new(12, expected_content_col),
                openidea_plugin::Position::new(12, expected_content_col + 7),
            )
        );

        let wrong_ns_props = index.get("App\\Models\\WorkOrder", "WorkOrder");
        assert_eq!(
            wrong_ns_props
                .iter()
                .map(|p| p.name.as_str())
                .collect::<Vec<_>>(),
            ["id", "wrong_ns"]
        );

        let order_props = index.get("App\\Entities\\Order", "Order");
        assert_eq!(
            order_props
                .iter()
                .map(|p| p.name.as_str())
                .collect::<Vec<_>>(),
            ["status"]
        );

        let legacy_props = index.get("App\\Legacy\\LegacyOrder", "LegacyOrder");
        assert_eq!(
            legacy_props
                .iter()
                .map(|p| p.name.as_str())
                .collect::<Vec<_>>(),
            ["legacy_code"]
        );

        let global_props = index.get("GlobalModel", "GlobalModel");
        assert_eq!(
            global_props
                .iter()
                .map(|p| p.name.as_str())
                .collect::<Vec<_>>(),
            ["global_col"]
        );
    }
}
