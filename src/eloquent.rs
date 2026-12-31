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
    Query {
        name: String,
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
    let tokens = tokenize(text, 0, cursor);
    let mut depth = 0i32;
    let mut min_depth = 0i32;
    for i in (0..tokens.len()).rev() {
        match &tokens[i].kind {
            Kind::Close('{') => depth += 1,
            Kind::Open('{') => {
                depth -= 1;
                if depth < min_depth {
                    min_depth = depth;
                    if let Some(prev) = i.checked_sub(1)
                        && let Some(fn_idx) = named_function_header(&tokens, prev)
                    {
                        return tokens[fn_idx].start;
                    }
                }
            }
            _ => {}
        }
    }
    0
}

fn named_function_header(tokens: &[Token], before_brace: usize) -> Option<usize> {
    let mut i = before_brace;
    let mut steps = 0usize;
    while steps < 40 {
        match &tokens[i].kind {
            Kind::Ident(w) if w.eq_ignore_ascii_case("function") => {
                return ident(tokens, i + 1).is_some().then_some(i);
            }
            Kind::Close(')') => {
                let mut depth = 0usize;
                let mut j = i;
                loop {
                    match tokens[j].kind {
                        Kind::Close(')') => depth += 1,
                        Kind::Open('(') => {
                            depth = depth.saturating_sub(1);
                            if depth == 0 {
                                i = j;
                                break;
                            }
                        }
                        _ => {}
                    }
                    if j == 0 {
                        return None;
                    }
                    j -= 1;
                }
            }
            Kind::Semicolon | Kind::Open('{') | Kind::Close('}') => return None,
            _ => {}
        }
        if i == 0 {
            return None;
        }
        i -= 1;
        steps += 1;
    }
    None
}

fn strip_parens(tokens: &[Token], mut from: usize, mut end: usize) -> (usize, usize) {
    while from + 1 < end && tokens[from].kind == Kind::Open('(') {
        let Some(close) = matching_close(tokens, from, end) else {
            break;
        };
        if close + 1 == end {
            from += 1;
            end = close;
        } else {
            break;
        }
    }
    (from, end)
}

fn enclosing_open_paren(tokens: &[Token], before: usize) -> Option<usize> {
    let mut depth = 0i32;
    for j in (0..before).rev() {
        match tokens[j].kind {
            Kind::Close(')') => depth += 1,
            Kind::Open(')') => {}
            Kind::Open('(') if depth == 0 => return Some(j),
            Kind::Open('(') => depth -= 1,
            _ => {}
        }
    }
    None
}

fn matching_close(tokens: &[Token], open: usize, end: usize) -> Option<usize> {
    let mut depth = 0usize;
    for (j, tok) in tokens.iter().enumerate().take(end).skip(open) {
        match tok.kind {
            Kind::Open(_) => depth += 1,
            Kind::Close(_) => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(j);
                }
            }
            _ => {}
        }
    }
    None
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

fn chain_from(
    text: &str,
    tokens: &[Token],
    mut i: usize,
    end: usize,
) -> Option<(Base, Vec<String>)> {
    let base = match &tokens.get(i)?.kind {
        Kind::Var(v) if v == "this" => Base::This,
        Kind::Var(v) => Base::Var(v.clone()),
        Kind::Ident(w)
            if (w.eq_ignore_ascii_case("auth") || w.eq_ignore_ascii_case("request"))
                && tokens.get(i + 1).is_some_and(|t| t.kind == Kind::Open('('))
                && tokens
                    .get(i + 2)
                    .is_some_and(|t| t.kind == Kind::Close(')'))
                && tokens.get(i + 3).is_some_and(|t| t.kind == Kind::ObjectOp)
                && ident(tokens, i + 4) == Some("user")
                && tokens.get(i + 5).is_some_and(|t| t.kind == Kind::Open('('))
                && tokens
                    .get(i + 6)
                    .is_some_and(|t| t.kind == Kind::Close(')')) =>
        {
            i += 6;
            Base::AuthUser
        }
        _ => return None,
    };
    let mut path = Vec::new();
    i += 1;
    while i < end {
        if tokens[i].kind != Kind::ObjectOp {
            return None;
        }
        let name = ident(tokens, i + 1)?.to_owned();
        if tokens.get(i + 2).is_some_and(|t| t.kind == Kind::Open('(')) {
            let close = matching_close(tokens, i + 2, end)?;
            path.push(format!("{name}()"));
            let _ = text;
            i = close + 1;
        } else {
            path.push(name);
            i += 2;
        }
    }
    Some((base, path))
}

fn is_qmark(text: &str, tok: &Token) -> bool {
    text.get(tok.start..tok.end) == Some("?")
}

fn is_double_qmark(text: &str, tokens: &[Token], k: usize) -> bool {
    tokens
        .get(k + 1)
        .is_some_and(|next| is_qmark(text, next) && next.start == tokens[k].end)
}

fn is_concrete_origin(o: &Option<Origin>) -> bool {
    o.is_some()
}

fn merge_branch_origins(left: Option<Origin>, right: Option<Origin>) -> Option<Origin> {
    if is_concrete_origin(&left) {
        left
    } else {
        right
    }
}

fn statement_origin(text: &str, tokens: &[Token], from: usize, end: usize) -> Option<Origin> {
    let (from, end) = strip_parens(tokens, from, end);
    if from >= end {
        return None;
    }
    let mut depth = 0i32;
    let mut k = from;
    while k < end {
        let tok = &tokens[k];
        match tok.kind {
            Kind::Open(_) => depth += 1,
            Kind::Close(_) => depth -= 1,
            Kind::Other if depth == 0 && is_qmark(text, tok) => {
                if is_double_qmark(text, tokens, k) {
                    let left = statement_origin(text, tokens, from, k);
                    let right = statement_origin(text, tokens, k + 2, end);
                    return merge_branch_origins(left, right);
                }
                if tokens.get(k + 1).is_some_and(|t| t.kind == Kind::Colon) {
                    let left = statement_origin(text, tokens, from, k);
                    let right = statement_origin(text, tokens, k + 2, end);
                    return merge_branch_origins(left, right);
                }
                let mut tdepth = 0usize;
                let mut bdepth = 0i32;
                let mut j = k + 1;
                while j < end {
                    match tokens[j].kind {
                        Kind::Open(_) => bdepth += 1,
                        Kind::Close(_) => bdepth -= 1,
                        Kind::Other if bdepth == 0 && is_qmark(text, &tokens[j]) => {
                            if is_double_qmark(text, tokens, j) {
                                j += 2;
                                continue;
                            }
                            if tokens.get(j + 1).is_some_and(|t| t.kind == Kind::Colon) {
                                j += 2;
                                continue;
                            }
                            tdepth += 1;
                        }
                        Kind::Colon if bdepth == 0 => {
                            if tdepth == 0 {
                                let then_o = statement_origin(text, tokens, k + 1, j);
                                let else_o = statement_origin(text, tokens, j + 1, end);
                                return merge_branch_origins(then_o, else_o);
                            }
                            tdepth -= 1;
                        }
                        _ => {}
                    }
                    j += 1;
                }
                return None;
            }
            _ => {}
        }
        k += 1;
    }
    let first = tokens.get(from)?;
    if ident(tokens, from) == Some("new") {
        return Some(Origin::Class {
            name: short(ident(tokens, from + 1)?),
            many: false,
        });
    }
    if ident(tokens, from) == Some("match")
        && tokens
            .get(from + 1)
            .is_some_and(|t| t.kind == Kind::Open('('))
        && let Some(cond_close) = matching_close(tokens, from + 1, end)
        && tokens
            .get(cond_close + 1)
            .is_some_and(|t| t.kind == Kind::Open('{'))
    {
        let body_open = cond_close + 1;
        let mut depth = 0i32;
        let mut arm_start: Option<usize> = None;
        let mut merged: Option<Origin> = None;
        for (k, tok) in tokens.iter().enumerate().take(end).skip(body_open) {
            match tok.kind {
                Kind::Open(_) => depth += 1,
                Kind::Close(_) => {
                    if depth == 1 && tok.kind == Kind::Close('}') {
                        if let Some(s) = arm_start.take() {
                            merged =
                                merge_branch_origins(merged, statement_origin(text, tokens, s, k));
                        }
                        break;
                    }
                    depth -= 1;
                }
                Kind::DoubleArrow if depth == 1 => {
                    arm_start = Some(k + 1);
                }
                Kind::Comma if depth == 1 => {
                    if let Some(s) = arm_start.take() {
                        merged = merge_branch_origins(merged, statement_origin(text, tokens, s, k));
                    }
                }
                _ => {}
            }
        }
        return merged;
    }
    if let Some(func) = ident(tokens, from)
        && tokens
            .get(from + 1)
            .is_some_and(|t| t.kind == Kind::Open('('))
        && let Some(close) = matching_close(tokens, from + 1, end)
        && close + 1 == end
    {
        if func.eq_ignore_ascii_case("tap") {
            let mut depth = 0i32;
            let mut arg_end = close;
            for (k, tok) in tokens.iter().enumerate().take(close).skip(from + 2) {
                match tok.kind {
                    Kind::Open(_) => depth += 1,
                    Kind::Close(_) => depth -= 1,
                    Kind::Comma if depth == 0 => {
                        arg_end = k;
                        break;
                    }
                    _ => {}
                }
            }
            return statement_origin(text, tokens, from + 2, arg_end);
        }
        if (func.eq_ignore_ascii_case("app") || func.eq_ignore_ascii_case("resolve"))
            && let Some(Kind::Ident(cls)) = tokens.get(from + 2).map(|t| &t.kind)
            && tokens
                .get(from + 3)
                .is_some_and(|t| t.kind == Kind::DoubleColon)
            && ident(tokens, from + 4).is_some_and(|k| k.eq_ignore_ascii_case("class"))
        {
            return Some(Origin::Class {
                name: short(cls),
                many: false,
            });
        }
    }
    if let Kind::Ident(class) = &first.kind
        && tokens.get(from + 1).map(|t| &t.kind) == Some(&Kind::DoubleColon)
        && ident(tokens, from + 2).is_some_and(|m| m.eq_ignore_ascii_case("make"))
        && tokens
            .get(from + 3)
            .is_some_and(|t| t.kind == Kind::Open('('))
        && class
            .rsplit('\\')
            .next()
            .is_some_and(|s| s.eq_ignore_ascii_case("app"))
        && let Some(Kind::Ident(cls)) = tokens.get(from + 4).map(|t| &t.kind)
        && tokens
            .get(from + 5)
            .is_some_and(|t| t.kind == Kind::DoubleColon)
        && ident(tokens, from + 6).is_some_and(|k| k.eq_ignore_ascii_case("class"))
    {
        return Some(Origin::Class {
            name: short(cls),
            many: false,
        });
    }
    if ident(tokens, from).is_some_and(|f| f.eq_ignore_ascii_case("app"))
        && tokens
            .get(from + 1)
            .is_some_and(|t| t.kind == Kind::Open('('))
        && tokens
            .get(from + 2)
            .is_some_and(|t| t.kind == Kind::Close(')'))
        && tokens
            .get(from + 3)
            .is_some_and(|t| t.kind == Kind::ObjectOp)
        && ident(tokens, from + 4).is_some_and(|m| m.eq_ignore_ascii_case("make"))
        && tokens
            .get(from + 5)
            .is_some_and(|t| t.kind == Kind::Open('('))
        && let Some(Kind::Ident(cls)) = tokens.get(from + 6).map(|t| &t.kind)
        && tokens
            .get(from + 7)
            .is_some_and(|t| t.kind == Kind::DoubleColon)
        && ident(tokens, from + 8).is_some_and(|k| k.eq_ignore_ascii_case("class"))
    {
        return Some(Origin::Class {
            name: short(cls),
            many: false,
        });
    }
    if let Kind::Ident(class) = &first.kind
        && tokens.get(from + 1).map(|t| &t.kind) == Some(&Kind::DoubleColon)
    {
        let mut calls = Vec::new();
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
                calls.push(name);
            }
        }
        let last = *calls.last()?;
        if SINGLE.contains(&last) {
            return Some(Origin::Class {
                name: short(class),
                many: false,
            });
        }
        if MANY.contains(&last) {
            return Some(Origin::Class {
                name: short(class),
                many: true,
            });
        }
        return match crate::relations::after_call(crate::relations::Shape::Query, last) {
            Some(crate::relations::Shape::Model) => Some(Origin::Class {
                name: short(class),
                many: false,
            }),
            Some(crate::relations::Shape::Many) => Some(Origin::Class {
                name: short(class),
                many: true,
            }),
            Some(crate::relations::Shape::Query) => Some(Origin::Query { name: short(class) }),
            Some(crate::relations::Shape::Factory) | None => Some(Origin::Chain {
                base: Base::Static(short(class)),
                path: calls.into_iter().map(|c| format!("{c}()")).collect(),
                element: false,
            }),
        };
    }
    let (base, path) = chain_from(text, tokens, from, end)?;
    Some(Origin::Chain {
        base,
        path,
        element: false,
    })
}

fn docblock_class(ty: &str) -> Option<String> {
    for part in ty.split('|') {
        let clean = part.trim().trim_start_matches('?');
        if clean.is_empty()
            || matches!(
                clean.to_ascii_lowercase().as_str(),
                "null"
                    | "mixed"
                    | "object"
                    | "array"
                    | "string"
                    | "int"
                    | "integer"
                    | "float"
                    | "double"
                    | "bool"
                    | "boolean"
                    | "void"
                    | "false"
                    | "true"
                    | "self"
                    | "static"
                    | "parent"
                    | "callable"
                    | "iterable"
                    | "never"
            )
        {
            continue;
        }
        if !clean.contains(['[', '<']) {
            return Some(short(clean));
        }
    }
    None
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
        let (Some(first), Some(second)) = (parts.next(), parts.next()) else {
            continue;
        };
        if second == needle
            && let Some(cls) = docblock_class(first)
        {
            found = Some(cls);
        } else if first == needle
            && let Some(cls) = docblock_class(second)
        {
            found = Some(cls);
        }
    }
    found
}

fn is_param_list_open(tokens: &[Token], open: usize) -> bool {
    let Some(prev) = open.checked_sub(1) else {
        return false;
    };
    if ident(tokens, prev).is_some_and(|w| {
        w.eq_ignore_ascii_case("catch")
            || w.eq_ignore_ascii_case("fn")
            || w.eq_ignore_ascii_case("function")
    }) {
        return true;
    }
    if ident(tokens, prev).is_some()
        && let Some(p2) = prev.checked_sub(1)
    {
        if ident(tokens, p2).is_some_and(|w| w.eq_ignore_ascii_case("function")) {
            return true;
        }
        if tokens[p2].kind == Kind::Other
            && p2.checked_sub(1).is_some_and(|p3| {
                ident(tokens, p3).is_some_and(|w| w.eq_ignore_ascii_case("function"))
            })
        {
            return true;
        }
    }
    false
}

fn param_type_before(text: &str, tokens: &[Token], var_idx: usize) -> Option<String> {
    if var_idx == 0 {
        return None;
    }
    let open = enclosing_open_paren(tokens, var_idx)?;
    if !is_param_list_open(tokens, open) {
        return None;
    }
    let mut i = var_idx;
    if i > open + 1 {
        let prev = &tokens[i - 1];
        if prev.kind == Kind::Other
            && matches!(text.get(prev.start..prev.end), Some("&") | Some("..."))
        {
            i -= 1;
        }
    }
    let mut found = None;
    let mut expect_type = true;
    while i > open {
        i -= 1;
        if i == open {
            break;
        }
        let tok = &tokens[i];
        match &tok.kind {
            Kind::Comma => break,
            Kind::Ident(c) => {
                let lower = c.to_ascii_lowercase();
                if matches!(
                    lower.as_str(),
                    "public" | "protected" | "private" | "readonly"
                ) {
                    break;
                }
                if matches!(
                    lower.as_str(),
                    "return"
                        | "echo"
                        | "new"
                        | "throw"
                        | "yield"
                        | "as"
                        | "case"
                        | "instanceof"
                        | "match"
                        | "clone"
                        | "and"
                        | "or"
                        | "xor"
                        | "print"
                ) {
                    return None;
                }
                if !expect_type {
                    return None;
                }
                if c.trim_start_matches(['?', '\\'])
                    .chars()
                    .next()
                    .is_some_and(char::is_uppercase)
                {
                    found = Some(short(c));
                }
                expect_type = false;
            }
            Kind::Other => match text.get(tok.start..tok.end) {
                Some("?") if !expect_type => {
                    expect_type = false;
                }
                Some("|") | Some("&") if !expect_type => {
                    expect_type = true;
                }
                _ => return None,
            },
            _ => return None,
        }
    }
    found
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ClosureKind {
    Anon,
    Arrow,
}

struct EnclosingClosure {
    kind: ClosureKind,
    header_start: usize,
    body_start: usize,
    params: Vec<String>,
    use_vars: Vec<String>,
}

fn param_names_in(tokens: &[Token], open: usize, close: usize) -> Vec<String> {
    let mut out = Vec::new();
    let mut depth = 0i32;
    for tok in &tokens[(open + 1).min(close)..close] {
        match &tok.kind {
            Kind::Open(_) => depth += 1,
            Kind::Close(_) => depth -= 1,
            Kind::Var(v) if depth == 0 => out.push(v.clone()),
            _ => {}
        }
    }
    out
}

fn enclosing_closures(tokens: &[Token]) -> Vec<EnclosingClosure> {
    let mut stack: Vec<(EnclosingClosure, Option<i32>)> = Vec::new();
    let mut brace_depth = 0i32;
    let mut paren_depth = 0i32;
    let mut i = 0usize;
    while i < tokens.len() {
        while let Some((top, end_marker)) = stack.last() {
            let ended = match (top.kind, end_marker) {
                (ClosureKind::Anon, Some(close_depth)) => brace_depth < *close_depth,
                (ClosureKind::Arrow, Some(target_paren)) => {
                    (paren_depth < *target_paren)
                        || (paren_depth == *target_paren
                            && matches!(
                                tokens[i].kind,
                                Kind::Semicolon | Kind::Comma | Kind::Close('}') | Kind::Close(']')
                            ))
                }
                _ => false,
            };
            if ended {
                stack.pop();
            } else {
                break;
            }
        }
        let is_anon_fn = ident(tokens, i).is_some_and(|w| w.eq_ignore_ascii_case("function"))
            && tokens.get(i + 1).is_some_and(|t| t.kind == Kind::Open('('));
        if is_anon_fn && let Some(p_close) = matching_close(tokens, i + 1, tokens.len()) {
            let params = param_names_in(tokens, i + 1, p_close);
            let mut use_vars = Vec::new();
            let mut k = p_close + 1;
            if ident(tokens, k).is_some_and(|w| w.eq_ignore_ascii_case("use"))
                && tokens.get(k + 1).is_some_and(|t| t.kind == Kind::Open('('))
                && let Some(u_close) = matching_close(tokens, k + 1, tokens.len())
            {
                use_vars = param_names_in(tokens, k + 1, u_close);
                k = u_close + 1;
            }
            if let Some(brace_idx) = (k..tokens.len()).find(|&idx| {
                matches!(
                    tokens[idx].kind,
                    Kind::Open('{') | Kind::Semicolon | Kind::Close(')')
                )
            }) && tokens[brace_idx].kind == Kind::Open('{')
                && matching_close(tokens, brace_idx, tokens.len()).is_none()
            {
                stack.push((
                    EnclosingClosure {
                        kind: ClosureKind::Anon,
                        header_start: i,
                        body_start: brace_idx + 1,
                        params,
                        use_vars,
                    },
                    Some(brace_depth + 1),
                ));
                brace_depth += 1;
                i = brace_idx + 1;
                continue;
            }
        }
        let is_arrow_fn = ident(tokens, i).is_some_and(|w| w.eq_ignore_ascii_case("fn"))
            && tokens.get(i + 1).is_some_and(|t| t.kind == Kind::Open('('));
        if is_arrow_fn
            && let Some(p_close) = matching_close(tokens, i + 1, tokens.len())
            && let Some(arrow_idx) = (p_close + 1..tokens.len()).find(|&idx| {
                matches!(
                    tokens[idx].kind,
                    Kind::DoubleArrow | Kind::Semicolon | Kind::Open('{')
                )
            })
            && tokens[arrow_idx].kind == Kind::DoubleArrow
        {
            let params = param_names_in(tokens, i + 1, p_close);
            stack.push((
                EnclosingClosure {
                    kind: ClosureKind::Arrow,
                    header_start: i,
                    body_start: arrow_idx + 1,
                    params,
                    use_vars: Vec::new(),
                },
                Some(paren_depth),
            ));
            i = arrow_idx + 1;
            continue;
        }
        match tokens[i].kind {
            Kind::Open('{') => brace_depth += 1,
            Kind::Close('}') => brace_depth = brace_depth.saturating_sub(1),
            Kind::Open('(') => paren_depth += 1,
            Kind::Close(')') => paren_depth = paren_depth.saturating_sub(1),
            _ => {}
        }
        i += 1;
    }
    stack.into_iter().map(|(c, _)| c).collect()
}

fn origin_in_slice(
    text: &str,
    tokens: &[Token],
    from: usize,
    to: usize,
    var: &str,
    skip_anon_bodies: bool,
) -> Option<Origin> {
    let mut found = None;
    let is_var = |t: &Token| matches!(&t.kind, Kind::Var(v) if v == var);
    let mut i = from;
    while i < to {
        if skip_anon_bodies
            && ident(tokens, i).is_some_and(|w| w.eq_ignore_ascii_case("function"))
            && tokens.get(i + 1).is_some_and(|t| t.kind == Kind::Open('('))
            && let Some(p_close) = matching_close(tokens, i + 1, to)
            && let Some(brace_idx) = (p_close + 1..to)
                .find(|&idx| matches!(tokens[idx].kind, Kind::Open('{') | Kind::Semicolon))
            && tokens[brace_idx].kind == Kind::Open('{')
        {
            i = matching_close(tokens, brace_idx, to).map_or(to, |c| c + 1);
            continue;
        }
        let t = &tokens[i];
        if !is_var(t) {
            i += 1;
            continue;
        }
        if let Some(class) = param_type_before(text, tokens, i) {
            found = Some(Origin::Class {
                name: class,
                many: false,
            });
            i += 1;
            continue;
        }
        if tokens.get(i + 1).map(|t| &t.kind) == Some(&Kind::Assign) {
            let mut end = to;
            let mut depth = 0i32;
            for (k, tok) in tokens.iter().enumerate().take(to).skip(i + 2) {
                match tok.kind {
                    Kind::Open(_) => depth += 1,
                    Kind::Close(_) if depth == 0 => {
                        end = k;
                        break;
                    }
                    Kind::Close(_) => depth -= 1,
                    Kind::Semicolon if depth == 0 => {
                        end = k;
                        break;
                    }
                    _ => {}
                }
            }
            if let Some(o) = statement_origin(text, tokens, i + 2, end) {
                found = Some(o);
            }
            i += 1;
            continue;
        }
        if tokens.get(i + 1).map(|t| &t.kind) == Some(&Kind::DoubleArrow) {
            i += 1;
            continue;
        }
        let as_at = if i > from && ident(tokens, i - 1) == Some("as") {
            Some(i - 1)
        } else if i >= from + 3
            && tokens[i - 1].kind == Kind::DoubleArrow
            && matches!(tokens[i - 2].kind, Kind::Var(_))
            && ident(tokens, i - 3) == Some("as")
        {
            Some(i - 3)
        } else {
            None
        };
        if let Some(as_at) = as_at
            && let Some(open) = enclosing_open_paren(tokens, as_at)
            && open > from
            && ident(tokens, open - 1) == Some("foreach")
        {
            if let Some((base, path)) = chain_from(text, tokens, open + 1, as_at) {
                found = Some(Origin::Chain {
                    base,
                    path,
                    element: true,
                });
            } else if let Some(origin) = statement_origin(text, tokens, open + 1, as_at) {
                match origin {
                    Origin::Class { name, many: true } => {
                        found = Some(Origin::Class { name, many: false });
                    }
                    Origin::Chain {
                        base,
                        path,
                        element: false,
                    } => {
                        found = Some(Origin::Chain {
                            base,
                            path,
                            element: true,
                        });
                    }
                    _ => {}
                }
            }
        }
        i += 1;
    }
    if let (Some(first), Some(last)) = (tokens.get(from), tokens.get(to.saturating_sub(1)))
        && from < to
        && let Some(slice) = text.get(first.start..last.end)
        && let Some(class) = docblock(slice, var)
    {
        return Some(Origin::Class {
            name: class,
            many: false,
        });
    }
    found
}

pub fn origin(text: &str, cursor: usize, var: &str) -> Option<Origin> {
    let cursor = cursor.min(text.len());
    let scope = scope_start(text, cursor);
    let tokens = tokenize(text, scope, cursor);
    let closures = enclosing_closures(&tokens);
    let mut upper = tokens.len();
    for closure in closures.iter().rev() {
        if let Some(found) = origin_in_slice(text, &tokens, closure.body_start, upper, var, true) {
            return Some(found);
        }
        if closure.params.iter().any(|p| p == var) {
            return origin_in_slice(
                text,
                &tokens,
                closure.header_start,
                closure.body_start,
                var,
                false,
            );
        }
        if closure.kind == ClosureKind::Anon && !closure.use_vars.iter().any(|u| u == var) {
            return None;
        }
        upper = closure.header_start;
    }
    let found = origin_in_slice(text, &tokens, 0, upper, var, true);
    if found.is_some() {
        return found;
    }
    if scope > 0 && closures.is_empty() {
        let header_start = text[..scope].rfind(['}', ';']).map_or(0, |i| i + 1);
        let pre = &text[header_start..scope];
        if let Some(open) = pre.rfind("/**")
            && let Some(close) = pre[open..].find("*/")
            && let Some(class) = docblock(&pre[open..open + close + 2], var)
        {
            return Some(Origin::Class {
                name: class,
                many: false,
            });
        }
    }
    None
}

const RELATED_QUERIES: [&str; 18] = [
    "wherehas",
    "orwherehas",
    "wheredoesnthave",
    "orwheredoesnthave",
    "withwherehas",
    "with",
    "load",
    "loadmissing",
    "withcount",
    "withexists",
    "withsum",
    "withavg",
    "withmax",
    "withmin",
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

fn contains_ascii_ic(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty()
        && haystack.len() >= needle.len()
        && haystack
            .windows(needle.len())
            .any(|w| w.eq_ignore_ascii_case(needle))
}

fn to_snake(name: &str) -> String {
    let mut out = String::new();
    for (i, c) in name.chars().enumerate() {
        if c.is_uppercase() {
            if i > 0 {
                out.push('_');
            }
            out.extend(c.to_lowercase());
        } else {
            out.push(c);
        }
    }
    out
}

pub fn model_accessors(text: &str) -> Vec<(String, String, usize)> {
    if !text.contains("Attribute") {
        return Vec::new();
    }
    let tokens = tokenize(text, 0, text.len());
    let mut out = Vec::new();
    for i in 0..tokens.len() {
        if !ident(&tokens, i).is_some_and(|w| w.eq_ignore_ascii_case("function")) {
            continue;
        }
        let Some(name_tok) = tokens.get(i + 1) else {
            continue;
        };
        let Kind::Ident(name) = &name_tok.kind else {
            continue;
        };
        if let Some(mid) = name
            .strip_prefix("get")
            .and_then(|r| r.strip_suffix("Attribute"))
            && mid.chars().next().is_some_and(char::is_uppercase)
        {
            out.push((
                to_snake(mid),
                format!("accessor · {name}()"),
                name_tok.start,
            ));
            continue;
        }
        if tokens.get(i + 2).map(|t| &t.kind) != Some(&Kind::Open('(')) {
            continue;
        }
        let Some(close) = matching_close(&tokens, i + 2, tokens.len()) else {
            continue;
        };
        if tokens.get(close + 1).map(|t| &t.kind) == Some(&Kind::Colon)
            && let Some(ret) = ident(&tokens, close + 2)
            && ret.rsplit('\\').next() == Some("Attribute")
        {
            out.push((
                to_snake(name),
                "accessor · Attribute".to_owned(),
                name_tok.start,
            ));
        }
    }
    out
}

fn agg_entry(method: &str, raw_rel: &str, col: Option<&str>) -> Option<(String, String)> {
    let trimmed = raw_rel.trim();
    let lower = trimmed.to_ascii_lowercase();
    let (rel_part, alias) = if let Some(pos) = lower.find(" as ") {
        (
            trimmed[..pos].trim(),
            Some(trimmed[pos + 4..].trim().to_owned()),
        )
    } else {
        (trimmed, None)
    };
    let rel_name = rel_part.split(':').next().unwrap_or(rel_part).trim();
    if rel_name.is_empty() {
        return None;
    }
    let rel_snake = to_snake(rel_name);
    let attr = match alias {
        Some(a) => a,
        None => match method {
            "withcount" => format!("{rel_snake}_count"),
            "withexists" => format!("{rel_snake}_exists"),
            "withsum" => format!("{rel_snake}_sum_{}", col.unwrap_or("value")),
            "withavg" => format!("{rel_snake}_avg_{}", col.unwrap_or("value")),
            "withmax" => format!("{rel_snake}_max_{}", col.unwrap_or("value")),
            "withmin" => format!("{rel_snake}_min_{}", col.unwrap_or("value")),
            _ => return None,
        },
    };
    (!attr.is_empty()).then_some((attr, rel_name.to_owned()))
}

pub fn query_aggregates(text: &str, cursor: usize, var: &str) -> Vec<(String, String)> {
    let cursor = cursor.min(text.len());
    if !contains_ascii_ic(&text.as_bytes()[..cursor], b"with") {
        return Vec::new();
    }
    let scope = scope_start(text, cursor);
    let tokens = tokenize(text, scope, cursor);
    let mut out = Vec::new();
    for (i, tok) in tokens.iter().enumerate() {
        if !matches!(&tok.kind, Kind::Var(v) if v == var)
            || tokens.get(i + 1).map(|t| &t.kind) != Some(&Kind::Assign)
        {
            continue;
        }
        let mut end = tokens.len();
        let mut depth = 0i32;
        for (k, t) in tokens.iter().enumerate().skip(i + 2) {
            match t.kind {
                Kind::Open(_) => depth += 1,
                Kind::Close(_) => depth -= 1,
                Kind::Semicolon if depth == 0 => {
                    end = k;
                    break;
                }
                _ => {}
            }
        }
        let mut k = i + 2;
        while k < end {
            let Some(name) = ident(&tokens, k) else {
                k += 1;
                continue;
            };
            let lower = name.to_ascii_lowercase();
            if !matches!(
                lower.as_str(),
                "withcount" | "withexists" | "withsum" | "withavg" | "withmax" | "withmin"
            ) || tokens.get(k + 1).map(|t| &t.kind) != Some(&Kind::Open('('))
            {
                k += 1;
                continue;
            }
            let Some(close) = matching_close(&tokens, k + 1, end) else {
                break;
            };
            let mut arg_idx = 0usize;
            let mut d = 0i32;
            let mut first_str: Option<String> = None;
            let mut rels: Vec<String> = Vec::new();
            let mut col: Option<String> = None;
            for t in &tokens[k + 2..close] {
                match &t.kind {
                    Kind::Open(_) => d += 1,
                    Kind::Close(_) => d -= 1,
                    Kind::Comma if d == 0 => arg_idx += 1,
                    Kind::Str { value, .. } => {
                        if d == 0 && arg_idx == 0 && first_str.is_none() {
                            first_str = Some(value.clone());
                        } else if d == 1 && arg_idx == 0 {
                            rels.push(value.clone());
                        } else if d == 0 && arg_idx == 1 && col.is_none() {
                            col = Some(value.clone());
                        }
                    }
                    _ => {}
                }
            }
            if let Some(s) = first_str {
                if let Some(pair) = agg_entry(&lower, &s, col.as_deref()) {
                    out.push(pair);
                }
            } else {
                for r in rels {
                    if let Some(pair) = agg_entry(&lower, &r, col.as_deref()) {
                        out.push(pair);
                    }
                }
            }
            k = close + 1;
        }
    }
    out
}

fn parse_phpdoc_property_line(line: &str) -> Option<(String, String, usize)> {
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
                    return Some((name.to_owned(), ty.to_owned(), name_offset));
                }
                byte_in_rest += tok_len;
            }
            return None;
        }
    }
    None
}

pub fn phpdoc_properties(text: &str) -> Vec<(String, String, usize)> {
    let mut out = Vec::new();
    let mut offset = 0usize;
    for line in text.split_inclusive('\n') {
        if let Some((name, ty, rel_off)) = parse_phpdoc_property_line(line) {
            out.push((name, ty, offset + rel_off));
        }
        offset += line.len();
    }
    out
}

pub fn fillable_fields(text: &str) -> Vec<(String, usize)> {
    if !text.contains("fillable") && !text.contains("Fillable") {
        return Vec::new();
    }
    let tokens = tokenize(text, 0, text.len());
    let mut out = Vec::new();
    for i in 0..tokens.len() {
        let array_start = if matches!(&tokens[i].kind, Kind::Var(v) if v == "fillable")
            && tokens.get(i + 1).is_some_and(|t| t.kind == Kind::Assign)
            && tokens.get(i + 2).is_some_and(|t| t.kind == Kind::Open('['))
        {
            Some(i + 2)
        } else if tokens[i].kind == Kind::Hash
            && tokens.get(i + 1).is_some_and(|t| t.kind == Kind::Open('['))
            && ident(&tokens, i + 2).is_some_and(|n| n.rsplit('\\').next() == Some("Fillable"))
            && tokens.get(i + 3).is_some_and(|t| t.kind == Kind::Open('('))
            && tokens.get(i + 4).is_some_and(|t| t.kind == Kind::Open('['))
        {
            Some(i + 4)
        } else {
            None
        };
        let Some(open) = array_start else {
            continue;
        };
        let mut depth = 0usize;
        for tok in tokens.iter().skip(open) {
            match &tok.kind {
                Kind::Open('[') => depth += 1,
                Kind::Close(']') => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        break;
                    }
                }
                Kind::Str { value, .. } if depth == 1 && !value.is_empty() => {
                    out.push((value.clone(), tok.start));
                }
                _ => {}
            }
        }
    }
    out
}

pub fn cast_fields(text: &str) -> Vec<(String, String, usize)> {
    if !text.contains("casts") {
        return Vec::new();
    }
    let tokens = tokenize(text, 0, text.len());
    let mut out = Vec::new();
    let mut push_array = |open: usize| {
        let mut depth = 0i32;
        let mut i = open;
        while i < tokens.len() {
            match &tokens[i].kind {
                Kind::Open('[') => depth += 1,
                Kind::Close(']') => {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                }
                Kind::Str { value, .. }
                    if depth == 1
                        && !value.is_empty()
                        && tokens
                            .get(i + 1)
                            .is_some_and(|t| t.kind == Kind::DoubleArrow) =>
                {
                    let start = tokens.get(i + 2).map_or(tokens[i].end, |t| t.start);
                    let mut end = start;
                    let mut j = i + 2;
                    let mut d = 0i32;
                    while j < tokens.len() {
                        match tokens[j].kind {
                            Kind::Open(_) => d += 1,
                            Kind::Close(_) if d == 0 => break,
                            Kind::Close(_) => d -= 1,
                            Kind::Comma if d == 0 => break,
                            _ => {}
                        }
                        end = tokens[j].end;
                        j += 1;
                    }
                    let expr = text.get(start..end).unwrap_or("").trim().to_owned();
                    out.push((value.clone(), expr, tokens[i].start));
                    i = j;
                    continue;
                }
                _ => {}
            }
            i += 1;
        }
    };
    for i in 0..tokens.len() {
        if matches!(&tokens[i].kind, Kind::Var(v) if v == "casts")
            && tokens.get(i + 1).is_some_and(|t| t.kind == Kind::Assign)
            && tokens.get(i + 2).is_some_and(|t| t.kind == Kind::Open('['))
        {
            push_array(i + 2);
        } else if ident(&tokens, i).is_some_and(|w| w.eq_ignore_ascii_case("function"))
            && ident(&tokens, i + 1).is_some_and(|w| w == "casts")
            && let Some(body_open) =
                (i + 2..tokens.len()).find(|&k| tokens[k].kind == Kind::Open('{'))
        {
            let mut depth = 0i32;
            for k in body_open..tokens.len() {
                match tokens[k].kind {
                    Kind::Open('{') => depth += 1,
                    Kind::Close('}') => {
                        depth -= 1;
                        if depth == 0 {
                            break;
                        }
                    }
                    _ if depth == 1
                        && ident(&tokens, k).is_some_and(|w| w.eq_ignore_ascii_case("return"))
                        && tokens.get(k + 1).is_some_and(|t| t.kind == Kind::Open('[')) =>
                    {
                        push_array(k + 1);
                    }
                    _ => {}
                }
            }
        }
    }
    out
}

pub fn attribute_list_fields(text: &str) -> Vec<(String, &'static str, usize)> {
    if !text.contains("hidden") && !text.contains("visible") && !text.contains("dates") {
        return Vec::new();
    }
    let tokens = tokenize(text, 0, text.len());
    let mut out = Vec::new();
    for i in 0..tokens.len() {
        let label = match &tokens[i].kind {
            Kind::Var(v) if v == "hidden" => "hidden",
            Kind::Var(v) if v == "visible" => "visible",
            Kind::Var(v) if v == "dates" => "dates",
            _ => continue,
        };
        if !tokens.get(i + 1).is_some_and(|t| t.kind == Kind::Assign)
            || !tokens.get(i + 2).is_some_and(|t| t.kind == Kind::Open('['))
        {
            continue;
        }
        let mut depth = 0usize;
        for tok in tokens.iter().skip(i + 2) {
            match &tok.kind {
                Kind::Open('[') => depth += 1,
                Kind::Close(']') => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        break;
                    }
                }
                Kind::Str { value, .. } if depth == 1 && !value.is_empty() && value != "*" => {
                    out.push((value.clone(), label, tok.start));
                }
                _ => {}
            }
        }
    }
    out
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
        assert_eq!(
            origin(&text, cursor, "builder"),
            Some(Origin::Query {
                name: "Order".into()
            })
        );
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
    fn rejects_ternary_and_bitwise_expressions_as_parameter_types() {
        let src = "<?php\nfunction f($actor, $rows) {\n    $order = Order::first();\n    $x = $actor instanceof Admin ? $order : null;\n    $flags = Order::first();\n    $y = SOME_CONST | $flags;\n    |\n}\n";
        let cursor = src.find('|').unwrap();
        let text = src.replace('|', "");
        let expected = Some(Origin::Class {
            name: "Order".into(),
            many: false,
        });
        assert_eq!(origin(&text, cursor, "order"), expected);
        assert_eq!(origin(&text, cursor, "flags"), expected);
    }

    #[test]
    fn isolates_anonymous_closure_and_shadows_arrow_parameters() {
        let c1 = "<?php\nfunction f() {\n    $x = Order::first();\n    collect([])->map(function ($x) {\n        return $x->|\n    });\n}\n";
        let cur1 = c1.find('|').unwrap();
        assert_eq!(origin(&c1.replace('|', ""), cur1, "x"), None);

        let c2 = "<?php\nfunction f() {\n    $order = Order::first();\n    collect([])->map(function ($y) {\n        return $order->|\n    });\n}\n";
        let cur2 = c2.find('|').unwrap();
        assert_eq!(origin(&c2.replace('|', ""), cur2, "order"), None);

        let c3 = "<?php\nfunction f() {\n    $order = Order::first();\n    collect([])->map(function ($y) use ($order) {\n        return $order->|\n    });\n}\n";
        let cur3 = c3.find('|').unwrap();
        assert_eq!(
            origin(&c3.replace('|', ""), cur3, "order"),
            Some(Origin::Class {
                name: "Order".into(),
                many: false
            })
        );

        let c4 = "<?php\nfunction f() {\n    $x = Order::first();\n    collect([])->map(fn ($x) => $x->|);\n}\n";
        let cur4 = c4.find('|').unwrap();
        assert_eq!(origin(&c4.replace('|', ""), cur4, "x"), None);

        let c5 = "<?php\nfunction f() {\n    $order = Order::first();\n    collect([])->map(fn ($y) => $order->|);\n}\n";
        let cur5 = c5.find('|').unwrap();
        assert_eq!(
            origin(&c5.replace('|', ""), cur5, "order"),
            Some(Origin::Class {
                name: "Order".into(),
                many: false
            })
        );
    }
}
