use crate::php::{Kind, Token, tokenize};

const SINGLE: [&str; 18] = [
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
    "createQuietly",
    "forceCreate",
    "forceCreateQuietly",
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
    while end > from + 1 && tokens[from].kind == Kind::Open('(') {
        let mut d = 0i32;
        let mut matched = None;
        for (k, tok) in tokens.iter().enumerate().take(end).skip(from) {
            match tok.kind {
                Kind::Open('(') => d += 1,
                Kind::Close(')') => {
                    d -= 1;
                    if d == 0 {
                        matched = Some(k);
                        break;
                    }
                }
                _ => {}
            }
        }
        if matched == Some(end - 1) {
            from += 1;
            end -= 1;
        } else {
            break;
        }
    }
    (from, end)
}

fn trim_expr(text: &str, tokens: &[Token], from: usize, mut end: usize) -> (usize, usize) {
    let mut depth = 0i32;
    for (k, tok) in tokens.iter().enumerate().take(end).skip(from) {
        match tok.kind {
            Kind::Open(_) => depth += 1,
            Kind::Close(_) => depth -= 1,
            Kind::Other
                if depth == 0
                    && text
                        .get(tok.start..tok.end)
                        .is_some_and(|s| s.starts_with('?')) =>
            {
                end = k;
                break;
            }
            _ => {}
        }
    }
    strip_parens(tokens, from, end)
}

fn enclosing_open_paren(tokens: &[Token], before: usize) -> Option<usize> {
    let mut depth = 0i32;
    for i in (0..before).rev() {
        match tokens[i].kind {
            Kind::Close(')') => depth += 1,
            Kind::Open('(') => {
                if depth == 0 {
                    return Some(i);
                }
                depth -= 1;
            }
            _ => {}
        }
    }
    None
}

fn matching_close(tokens: &[Token], open: usize, end: usize) -> Option<usize> {
    let mut depth = 0usize;
    for (k, tok) in tokens.iter().enumerate().take(end).skip(open) {
        match tok.kind {
            Kind::Open('(') => depth += 1,
            Kind::Close(')') => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(k);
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
    from: usize,
    end: usize,
) -> Option<(Base, Vec<String>)> {
    let (mut i, end) = trim_expr(text, tokens, from, end);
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
        let name = ident(tokens, i + 1)?;
        if i + 2 < end && tokens[i + 2].kind == Kind::Open('(') {
            let close = matching_close(tokens, i + 2, end)?;
            path.push(format!("{name}()"));
            i = close + 1;
        } else {
            path.push(name.to_owned());
            i += 2;
        }
    }
    Some((base, path))
}

fn is_qmark(text: &str, tok: &Token) -> bool {
    tok.kind == Kind::Other && text.get(tok.start..tok.end) == Some("?")
}

fn is_double_qmark(text: &str, tokens: &[Token], k: usize) -> bool {
    tokens
        .get(k)
        .zip(tokens.get(k + 1))
        .is_some_and(|(a, b)| is_qmark(text, a) && is_qmark(text, b) && a.end == b.start)
}

fn is_concrete_origin(o: &Option<Origin>) -> bool {
    matches!(o, Some(Origin::Class { .. } | Origin::Query { .. }))
}

fn merge_branch_origins(left: Option<Origin>, right: Option<Origin>) -> Option<Origin> {
    if is_concrete_origin(&left) {
        left
    } else if is_concrete_origin(&right) {
        right
    } else {
        left.or(right)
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
            || clean.contains(['[', '<', '{', '('])
            || matches!(
                clean.to_ascii_lowercase().as_str(),
                "null"
                    | "mixed"
                    | "bool"
                    | "boolean"
                    | "false"
                    | "true"
                    | "int"
                    | "integer"
                    | "float"
                    | "double"
                    | "string"
                    | "array"
                    | "object"
                    | "callable"
                    | "iterable"
                    | "void"
                    | "never"
            )
        {
            continue;
        }
        let s = short(clean);
        if s.chars().next().is_some_and(char::is_uppercase) {
            return Some(s);
        }
    }
    None
}

fn docblock(text: &str, var: &str) -> Option<String> {
    let needle = format!("${var}");
    let mut found = None;
    for line in text.lines() {
        let line = line.trim();
        for tag in ["@var ", "@param "] {
            let Some(rest) = line.find(tag).map(|i| line[i + tag.len()..].trim_start()) else {
                continue;
            };
            let mut parts = rest.split_whitespace();
            let (Some(first), Some(second)) = (parts.next(), parts.next()) else {
                continue;
            };
            let class_part = if second == needle {
                Some(first)
            } else if tag == "@var " && first == needle {
                Some(second)
            } else {
                None
            };
            if let Some(ty) = class_part
                && let Some(cls) = docblock_class(ty)
            {
                found = Some(cls);
            }
        }
    }
    found
}

fn param_type_before(text: &str, tokens: &[Token], var_idx: usize) -> Option<String> {
    if var_idx == 0 {
        return None;
    }
    let mut i = var_idx;
    let mut found = None;
    while i > 0 {
        i -= 1;
        let tok = &tokens[i];
        match &tok.kind {
            Kind::Ident(c) => {
                if matches!(
                    c.to_ascii_lowercase().as_str(),
                    "return" | "echo" | "new" | "throw" | "yield" | "as" | "case" | "instanceof"
                ) {
                    break;
                }
                if c.trim_start_matches(['?', '\\'])
                    .chars()
                    .next()
                    .is_some_and(char::is_uppercase)
                {
                    found = Some(short(c));
                }
            }
            Kind::Other
                if matches!(
                    text.get(tok.start..tok.end),
                    Some("|") | Some("?") | Some("&")
                ) => {}
            _ => break,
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
        if let Some(class) = param_type_before(text, &tokens, i) {
            found = Some(Origin::Class {
                name: class,
                many: false,
            });
            continue;
        }
        if tokens.get(i + 1).map(|t| &t.kind) == Some(&Kind::Assign) {
            let mut end = tokens.len();
            let mut depth = 0i32;
            for (k, tok) in tokens.iter().enumerate().skip(i + 2) {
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
            if let Some(o) = statement_origin(text, &tokens, i + 2, end) {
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
        let Some(open) = enclosing_open_paren(&tokens, as_at) else {
            continue;
        };
        if open == 0 || ident(&tokens, open - 1) != Some("foreach") {
            continue;
        }
        if let Some((base, path)) = chain_from(text, &tokens, open + 1, as_at) {
            found = Some(Origin::Chain {
                base,
                path,
                element: true,
            });
        } else if let Some(origin) = statement_origin(text, &tokens, open + 1, as_at) {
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
    if let Some(class) = docblock(&text[scope..cursor], var) {
        return Some(Origin::Class {
            name: class,
            many: false,
        });
    }
    if scope > 0 {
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
    found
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
            let key_pos = if k >= 1
                && ident(&tokens, k - 1).is_some_and(|w| w.eq_ignore_ascii_case("static"))
            {
                k - 1
            } else {
                k
            };
            if key_pos >= 2
                && tokens[key_pos - 1].kind == Kind::DoubleArrow
                && let Kind::Str { value, .. } = &tokens[key_pos - 2].kind
            {
                key = Some(value.split(':').next().unwrap_or(value).to_owned());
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
                Some(Kind::Str { value, .. }) if tokens[open + 2].start < tokens[k].start => (
                    Some(value.split(':').next().unwrap_or(value).to_owned()),
                    true,
                ),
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

fn parse_table_and_alias(raw: &str) -> (String, Option<String>) {
    let trimmed = raw.trim();
    let lower = trimmed.to_ascii_lowercase();
    if let Some(pos) = lower.find(" as ") {
        let table = trimmed[..pos]
            .trim()
            .rsplit('.')
            .next()
            .unwrap_or(trimmed)
            .to_owned();
        let alias = trimmed[pos + 4..].trim().to_owned();
        if !table.is_empty() && !alias.is_empty() {
            return (table, Some(alias));
        }
    }
    let table = trimmed.rsplit('.').next().unwrap_or(trimmed).to_owned();
    (table, None)
}

fn db_table_from_tokens(
    tokens: &[Token],
    from: usize,
    end: usize,
) -> Option<(String, std::collections::BTreeMap<String, String>)> {
    let mut base = None;
    let mut aliases = std::collections::BTreeMap::new();
    let mut i = from;
    while i < end {
        let Some(name) = ident(tokens, i) else {
            i += 1;
            continue;
        };
        if tokens.get(i + 1).map(|t| &t.kind) != Some(&Kind::Open('(')) {
            i += 1;
            continue;
        }
        let is_table_call = name.eq_ignore_ascii_case("table")
            && i >= 2
            && ((tokens[i - 1].kind == Kind::DoubleColon
                && ident(tokens, i - 2).is_some_and(|c| {
                    c.rsplit('\\')
                        .next()
                        .is_some_and(|s| s.eq_ignore_ascii_case("db"))
                }))
                || tokens[i - 1].kind == Kind::ObjectOp);
        let is_join = matches!(
            name.to_ascii_lowercase().as_str(),
            "join" | "leftjoin" | "rightjoin" | "crossjoin"
        ) && i >= 1
            && tokens[i - 1].kind == Kind::ObjectOp;
        if (is_table_call || is_join)
            && let Some(Kind::Str { value, .. }) = tokens.get(i + 2).map(|t| &t.kind)
        {
            let (table, alias) = parse_table_and_alias(value);
            if !table.is_empty() {
                if let Some(a) = alias {
                    aliases.insert(a, table.clone());
                }
                if is_table_call && base.is_none() {
                    base = Some(table);
                }
            }
        }
        i += 1;
    }
    base.map(|b| (b, aliases))
}

fn contains_ascii_ic(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty()
        && haystack.len() >= needle.len()
        && haystack
            .windows(needle.len())
            .any(|w| w.eq_ignore_ascii_case(needle))
}

/// Extract `(primary_table, alias_to_table_map)` for a `DB::table(...)` chain ending at
/// `call_start`, including `leftJoin`/`join` aliases and split `$q = DB::table(...); $q->...`.
pub fn db_table_context(
    text: &str,
    call_start: usize,
) -> Option<(String, std::collections::BTreeMap<String, String>)> {
    let cursor = call_start.min(text.len());
    if !contains_ascii_ic(&text.as_bytes()[..cursor], b"table") {
        return None;
    }
    let scope = scope_start(text, cursor);
    let tokens = tokenize(text, scope, (cursor + 1).min(text.len()));
    let open = tokens
        .iter()
        .rposition(|t| t.start == call_start && t.kind == Kind::Open('('))?;
    // Walk backwards to the start of the current statement/expression.
    let mut stmt_start = open;
    let mut depth = 0i32;
    while stmt_start > 0 {
        stmt_start -= 1;
        match tokens[stmt_start].kind {
            Kind::Close(_) => depth += 1,
            Kind::Open(_) if depth > 0 => depth -= 1,
            Kind::Semicolon | Kind::Assign | Kind::Open('{') | Kind::Open('(') if depth == 0 => {
                stmt_start += 1;
                break;
            }
            _ => {}
        }
    }
    let mut direct = db_table_from_tokens(&tokens, stmt_start, open);
    if direct.is_none()
        && let Some(Kind::Var(var)) = tokens.get(stmt_start).map(|t| &t.kind)
    {
        for (i, tok) in tokens.iter().enumerate().take(stmt_start) {
            if matches!(&tok.kind, Kind::Var(v) if v == var)
                && tokens.get(i + 1).map(|t| &t.kind) == Some(&Kind::Assign)
            {
                let mut end = stmt_start;
                let mut d = 0i32;
                for (k, t) in tokens.iter().enumerate().take(stmt_start).skip(i + 2) {
                    match t.kind {
                        Kind::Open(_) => d += 1,
                        Kind::Close(_) => d -= 1,
                        Kind::Semicolon if d == 0 => {
                            end = k;
                            break;
                        }
                        _ => {}
                    }
                }
                if let Some(found) = db_table_from_tokens(&tokens, i + 2, end) {
                    direct = Some(found);
                }
            }
        }
        // Also merge any join aliases declared between the variable assignment and call_start.
        if let Some((_, ref mut aliases)) = direct {
            if let Some((_, extra)) = db_table_from_tokens(&tokens, stmt_start, open) {
                aliases.extend(extra);
            } else {
                let mut i = stmt_start;
                while i < open {
                    if let Some(name) = ident(&tokens, i)
                        && matches!(
                            name.to_ascii_lowercase().as_str(),
                            "join" | "leftjoin" | "rightjoin" | "crossjoin"
                        )
                        && tokens.get(i + 1).map(|t| &t.kind) == Some(&Kind::Open('('))
                        && let Some(Kind::Str { value, .. }) = tokens.get(i + 2).map(|t| &t.kind)
                    {
                        let (table, alias) = parse_table_and_alias(value);
                        if let Some(a) = alias
                            && !table.is_empty()
                        {
                            aliases.insert(a, table);
                        }
                    }
                    i += 1;
                }
            }
        }
    }
    direct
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

/// Extract legacy (`getXxxAttribute`) and modern (`(): Attribute`) Eloquent accessors.
/// Returns `(snake_attr_name, detail, method_name_byte_offset)`.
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
        let mut depth = 0usize;
        let mut close = None;
        for (k, tok) in tokens.iter().enumerate().skip(i + 2) {
            match tok.kind {
                Kind::Open('(') => depth += 1,
                Kind::Close(')') => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        close = Some(k);
                        break;
                    }
                }
                _ => {}
            }
        }
        let Some(close) = close else {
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

/// Extract virtual aggregate attribute names (`details_count`, `items_sum_amount`, etc.)
/// declared via `withCount`, `withSum`, `withAvg`, `withMax`, `withMin`, `withExists`
/// on the query that assigned `$var`.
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
                            // Skip closure keys followed by `=>` or keep them as relation names.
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

/// Extract `@property`, `@property-read`, and `@property-write` declarations from PHPDoc.
/// Returns `(name_without_dollar, type_str, byte_offset_of_name)`.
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

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IdeHelperProp {
    pub name: String,
    pub ty: String,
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
                let Some((name, ty, rel_off)) = parse_phpdoc_property_line(slice) else {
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
                        // keep doc_just_closed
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

/// Extract `@property`, `@property-read`, and `@property-write` declarations for a model
/// from a `barryvdh/laravel-ide-helper` `_ide_helper_models.php` file.
/// Returns `(name_without_dollar, type_str, full_file_byte_offset_of_name)`.
#[cfg(test)]
pub fn ide_helper_properties(text: &str, fqn: &str, short: &str) -> Vec<(String, String, usize)> {
    let target_fqn = fqn.trim_start_matches('\\');
    let has_ns = target_fqn.contains('\\');
    let mut best_doc: Option<(usize, usize)> = None;

    for class_name in [short.to_owned(), format!("IdeHelper{short}")] {
        let needle = format!("class {class_name}");
        let mut from = 0usize;
        while let Some(pos) = text[from..].find(&needle) {
            let abs = from + pos;
            from = abs + needle.len();
            let before_ok = abs == 0 || !text[..abs].chars().next_back().is_some_and(is_word);
            let after_ok = text[abs + needle.len()..]
                .chars()
                .next()
                .is_none_or(|c| !is_word(c));
            if !before_ok || !after_ok {
                continue;
            }
            let prefix = &text[..abs];
            let trimmed = prefix.trim_end();
            let mut doc_end = trimmed.len();
            loop {
                let before = trimmed[..doc_end].trim_end();
                if let Some(word) = ["abstract", "final", "readonly"]
                    .into_iter()
                    .find(|w| before.ends_with(w))
                    && before[..before.len() - word.len()]
                        .chars()
                        .next_back()
                        .is_none_or(|c| !is_word(c))
                {
                    doc_end = before.len() - word.len();
                    continue;
                }
                doc_end = before.len();
                break;
            }
            let Some(doc_open) = trimmed[..doc_end]
                .strip_suffix("*/")
                .and_then(|s| s.rfind("/**"))
            else {
                continue;
            };
            let ns = text[..abs]
                .rfind("namespace ")
                .and_then(|ns_pos| {
                    let rest = &text[ns_pos + "namespace ".len()..];
                    let end = rest.find(['{', ';'])?;
                    Some(rest[..end].trim().trim_start_matches('\\'))
                })
                .unwrap_or("");
            let candidate_fqn = if ns.is_empty() {
                short.to_owned()
            } else {
                format!("{ns}\\{short}")
            };
            if has_ns && candidate_fqn.eq_ignore_ascii_case(target_fqn) {
                return phpdoc_properties(&text[doc_open..doc_end])
                    .into_iter()
                    .map(|(n, ty, off)| (n, ty, doc_open + off))
                    .collect();
            }
            if best_doc.is_none() {
                best_doc = Some((doc_open, doc_end));
            }
        }
    }

    best_doc
        .map(|(doc_open, doc_end)| {
            phpdoc_properties(&text[doc_open..doc_end])
                .into_iter()
                .map(|(n, ty, off)| (n, ty, doc_open + off))
                .collect()
        })
        .unwrap_or_default()
}

/// Extract literal field names from `$fillable = [...]` or `#[Fillable([...])]`
/// along with the byte offset of each field name inside the string literal.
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

/// Extract literal cast keys and expressions from `$casts = [...]` or `function casts(): array { return [...]; }`
/// along with the full-document byte offset of each key inside the string literal.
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

/// Extract literal string elements from `$hidden`, `$visible`, and `$dates` array properties
/// along with the property label and full-document byte offset inside the string literal.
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

#[cfg(test)]
mod tests {
    use super::*;

    fn access(text: &str) -> Option<(Base, Vec<String>, String)> {
        let cursor = text.rfind('|').unwrap();
        let text = format!("{}{}", &text[..cursor], &text[cursor + 1..]);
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
        let cursor = text.rfind('|').unwrap();
        let text = format!("{}{}", &text[..cursor], &text[cursor + 1..]);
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
    fn infers_across_closures_split_builders_and_foreach_expressions() {
        let text = r#"<?php
class ProductController
{
    public function show($paginator)
    {
        $res = ProductImage::query()
            ->where(function ($q) {
                $q->where('active', true);
            })
            ->first();

        $list = ProductImage::query()
            ->where(function ($q) {
                $q->where('sort_order', '>', 0);
            })
            ->get();

        foreach ($list ?? [] as $row) {
        }

        $q = ProductImage::query();
        $split = $q->first();

        foreach (ProductImage::query()->get() as $direct) {
        }

        foreach ($paginator->items() as $pageItem) {
        }
        |
    }
}
"#;
        let cursor = text.rfind('|').unwrap();
        let text = format!("{}{}", &text[..cursor], &text[cursor + 1..]);
        let class = |name: &str, many: bool| {
            Some(Origin::Class {
                name: name.into(),
                many,
            })
        };
        assert_eq!(origin(&text, cursor, "res"), class("ProductImage", false));
        assert_eq!(origin(&text, cursor, "list"), class("ProductImage", true));
        assert_eq!(
            origin(&text, cursor, "row"),
            Some(Origin::Chain {
                base: Base::Var("list".into()),
                path: vec![],
                element: true
            })
        );
        assert_eq!(
            origin(&text, cursor, "q"),
            Some(Origin::Query {
                name: "ProductImage".into()
            })
        );
        assert_eq!(
            origin(&text, cursor, "split"),
            Some(Origin::Chain {
                base: Base::Var("q".into()),
                path: vec!["first()".into()],
                element: false
            })
        );
        assert_eq!(
            origin(&text, cursor, "direct"),
            class("ProductImage", false)
        );
        assert_eq!(
            origin(&text, cursor, "pageItem"),
            Some(Origin::Chain {
                base: Base::Var("paginator".into()),
                path: vec!["items()".into()],
                element: true
            })
        );
    }

    #[test]
    fn extracts_phpdoc_properties_and_fillable_fields() {
        let model = r#"<?php
/**
 * @property int $id
 * @property-read string|null $full_url
 * @property-write bool $flag
 */
#[Fillable(['attr_a', 'attr_b'])]
class ProductImage extends Model
{
    protected $fillable = ['url', 'sort_order'];
}
"#;
        let props: Vec<(String, String)> = phpdoc_properties(model)
            .into_iter()
            .map(|(n, ty, off)| {
                assert_eq!(&model[off..off + n.len()], n);
                (n, ty)
            })
            .collect();
        assert_eq!(
            props,
            [
                ("id".into(), "int".into()),
                ("full_url".into(), "string|null".into()),
                ("flag".into(), "bool".into()),
            ]
        );
        let fillable: Vec<String> = fillable_fields(model)
            .into_iter()
            .map(|(n, off)| {
                assert_eq!(&model[off..off + n.len()], n);
                n
            })
            .collect();
        assert_eq!(fillable, ["attr_a", "attr_b", "url", "sort_order"]);
    }

    #[test]
    fn extracts_casts_and_attribute_lists_with_offsets() {
        let model = r#"<?php
class WorkOrderDetail extends Model
{
    protected $hidden = ['secret', '*'];
    protected $visible = ['content'];
    protected $dates = ['replied_at'];
    protected $casts = ['is_last' => 'boolean'];
    protected function casts(): array
    {
        return ['from' => 'integer'];
    }
}
"#;
        let casts: Vec<(String, String)> = cast_fields(model)
            .into_iter()
            .map(|(k, v, off)| {
                assert_eq!(&model[off..off + k.len()], k);
                (k, v)
            })
            .collect();
        assert_eq!(
            casts,
            [
                ("is_last".into(), "boolean".into()),
                ("from".into(), "integer".into()),
            ]
        );
        let lists: Vec<(String, &str)> = attribute_list_fields(model)
            .into_iter()
            .map(|(k, label, off)| {
                assert_eq!(&model[off..off + k.len()], k);
                (k, label)
            })
            .collect();
        assert_eq!(
            lists,
            [
                ("secret".into(), "hidden"),
                ("content".into(), "visible"),
                ("replied_at".into(), "dates"),
            ]
        );
    }

    #[test]
    fn docblock_supports_unions_reversed_order_and_param() {
        let text = r#"<?php
/**
 * @param WorkOrder|null $order
 */
function handle($order) {
    /** @var $detail WorkOrderDetail */
    $detail = foo();
    /** @var null|\App\Entities\AddServiceCost $cost */
    $cost = bar();
    |
}
"#;
        let cursor = text.rfind('|').unwrap();
        let text = format!("{}{}", &text[..cursor], &text[cursor + 1..]);
        let class = |name: &str| {
            Some(Origin::Class {
                name: name.into(),
                many: false,
            })
        };
        assert_eq!(origin(&text, cursor, "order"), class("WorkOrder"));
        assert_eq!(origin(&text, cursor, "detail"), class("WorkOrderDetail"));
        assert_eq!(origin(&text, cursor, "cost"), class("AddServiceCost"));
    }

    #[test]
    fn closure_param_supports_static_callbacks_two_arg_with_and_column_suffix() {
        let cases = [
            (
                "<?php\nWorkOrder::query()->with(['addServiceCost:id,yc_add_service_id' => static function ($query) {\n    $query->select(['|yc_add_service_id']);\n}]);\n",
                "WorkOrder",
                Some("addServiceCost"),
            ),
            (
                "<?php\nWorkOrder::query()->with('discounts', fn ($q) => $q->orderBy('|id', 'desc'));\n",
                "WorkOrder",
                Some("discounts"),
            ),
        ];
        for (raw, head, related) in cases {
            let cursor = raw.find('|').unwrap();
            let text = raw.replacen('|', "", 1);
            let var = if raw.contains("$query") { "query" } else { "q" };
            let param = closure_param(&text, cursor, var).expect(raw);
            assert_eq!(param.head, head);
            assert_eq!(param.related.as_deref(), related);
            assert!(param.builder);
        }
    }

    #[test]
    fn infers_ternary_elvis_null_coalesce_union_param_and_if_assign() {
        let text = r#"<?php
function reply(WorkOrder|int $id, $existing, array $cache) {
    $a = is_int($id) ? WorkOrder::query()->find($id) : $id;
    $b = $id instanceof WorkOrder ? $id : WorkOrder::query()->find($id);
    $c = $existing ?: WorkOrder::find($id);
    $d = $cache[$id] ?? WorkOrder::find($id);
    if (!$e = WorkOrder::find($id)) {
        return;
    }
    |
}
"#;
        let cursor = text.rfind('|').unwrap();
        let text = format!("{}{}", &text[..cursor], &text[cursor + 1..]);
        let class = Some(Origin::Class {
            name: "WorkOrder".into(),
            many: false,
        });
        assert_eq!(origin(&text, cursor, "id"), class);
        for var in ["a", "b", "c", "d", "e"] {
            assert_eq!(origin(&text, cursor, var), class, "{var}");
        }
    }

    #[test]
    fn phpdoc_properties_and_ide_helper_models() {
        let model = "<?php\n/**\n * @property array<string, mixed>|null $meta\n * @property string $content\n */\nclass X {}\n";
        let props: Vec<(String, String)> = phpdoc_properties(model)
            .into_iter()
            .map(|(n, ty, off)| {
                assert_eq!(&model[off..off + n.len()], n);
                (n, ty)
            })
            .collect();
        assert_eq!(
            props,
            [
                ("meta".into(), "array<string, mixed>|null".into()),
                ("content".into(), "string".into()),
            ]
        );

        let helper = r#"<?php
namespace App\Models {
    /**
     * @property int $id
     * @property string $wrong_ns
     */
    class WorkOrderDetail extends \Eloquent {}
}
namespace App\Entities {
    /**
     * @property int $id
     * @property string $content
     * @property int $wms_visible
     */
    class WorkOrderDetail extends \Eloquent {}
    /**
     * @property string $status
     */
    class IdeHelperWorkOrder {}
}
"#;
        let detail_props: Vec<String> =
            ide_helper_properties(helper, "App\\Entities\\WorkOrderDetail", "WorkOrderDetail")
                .into_iter()
                .map(|(n, _, off)| {
                    assert_eq!(&helper[off..off + n.len()], n);
                    n
                })
                .collect();
        assert_eq!(detail_props, ["id", "content", "wms_visible"]);

        let order_props: Vec<String> =
            ide_helper_properties(helper, "App\\Entities\\WorkOrder", "WorkOrder")
                .into_iter()
                .map(|(n, _, off)| {
                    assert_eq!(&helper[off..off + n.len()], n);
                    n
                })
                .collect();
        assert_eq!(order_props, ["status"]);
    }

    #[test]
    fn infers_match_tap_and_container_calls() {
        let text = r#"<?php
function handle($kind, $w) {
    $a = match ($kind) {
        'new' => WorkOrder::create([]),
        default => WorkOrder::query()->find(1),
    };
    $b = tap(WorkOrder::find(1), fn ($o) => $o->save());
    $c = app(WorkOrderService::class);
    $d = resolve(\App\Services\WorkOrderService::class);
    $e = App::make(WorkOrderService::class);
    $f = app()->make(WorkOrderService::class);
    |
}
"#;
        let cursor = text.rfind('|').unwrap();
        let text = format!("{}{}", &text[..cursor], &text[cursor + 1..]);
        let cls = |name: &str| {
            Some(Origin::Class {
                name: name.into(),
                many: false,
            })
        };
        assert_eq!(origin(&text, cursor, "a"), cls("WorkOrder"));
        assert_eq!(origin(&text, cursor, "b"), cls("WorkOrder"));
        assert_eq!(origin(&text, cursor, "c"), cls("WorkOrderService"));
        assert_eq!(origin(&text, cursor, "d"), cls("WorkOrderService"));
        assert_eq!(origin(&text, cursor, "e"), cls("WorkOrderService"));
        assert_eq!(origin(&text, cursor, "f"), cls("WorkOrderService"));
    }

    #[test]
    fn extracts_accessors_and_query_aggregates() {
        let model = r#"<?php
class WorkOrder extends Model
{
    public function getStatusTextAttribute(): string { return ''; }

    protected function fullTitle(): Attribute
    {
        return Attribute::make(get: fn () => '');
    }
}
"#;
        let accs: Vec<(String, String)> = model_accessors(model)
            .into_iter()
            .map(|(n, d, _)| (n, d))
            .collect();
        assert_eq!(
            accs,
            [
                (
                    "status_text".into(),
                    "accessor · getStatusTextAttribute()".into()
                ),
                ("full_title".into(), "accessor · Attribute".into()),
            ]
        );

        let code = r#"<?php
function show() {
    $workOrder = WorkOrder::query()
        ->withCount(['details', 'discounts as active_discounts_count'])
        ->withSum('items', 'amount')
        ->withExists('owner')
        ->first();
    |
}
"#;
        let cursor = code.rfind('|').unwrap();
        let code = format!("{}{}", &code[..cursor], &code[cursor + 1..]);
        assert_eq!(
            query_aggregates(&code, cursor, "workOrder"),
            [
                ("details_count".into(), "details".into()),
                ("active_discounts_count".into(), "discounts".into()),
                ("items_sum_amount".into(), "items".into()),
                ("owner_exists".into(), "owner".into()),
            ]
        );
    }

    #[test]
    fn ide_helper_index_parses_namespaces_idehelper_prefix_and_utf16_ranges() {
        let helper = r#"<?php
namespace App\Models {
    /**
     * @property int $id
     * @property string $wrong_ns
     */
    class WorkOrder extends \Eloquent {}
}
namespace App\Entities {
    /**
     * 中文注释说明
     * @property int $id 主键
     * @property-read string $content 内容
     * @property-write int $wms_visible 可见性
     */
    final class WorkOrder extends \Eloquent {}

    #[AllowDynamicProperties]
    /** @property string $status 状态 */
    class IdeHelperOrder {}
}
namespace App\Legacy;
/**
 * @property string $legacy_code
 */
class LegacyOrder {}
namespace {
    /** @property string $global_col */
    class GlobalModel {}
}
"#;
        let index = IdeHelperIndex::parse(helper);

        let entity_props = index.get("App\\Entities\\WorkOrder", "WorkOrder");
        assert_eq!(
            entity_props
                .iter()
                .map(|p| (p.name.as_str(), p.ty.as_str()))
                .collect::<Vec<_>>(),
            [("id", "int"), ("content", "string"), ("wms_visible", "int"),]
        );
        // Line 11: "     * @property int $id 主键" -> UTF-16 col of "id"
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
