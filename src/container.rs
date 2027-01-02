use crate::casts;
use crate::eloquent;
use crate::indexer;
use crate::objects;
use crate::php::{Kind, Token, tokenize};
use crate::project::{self, Lines};
use openidea_plugin::{Location, Project};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

const MAX_TYPE_HOPS: usize = 12;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeclaredMethod {
    pub class_fqn: String,
    pub name: String,
    pub start: usize,
    pub end: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MethodCall {
    pub class_fqn: String,
    pub method: String,
    pub start: usize,
    pub end: usize,
}

#[derive(Clone, Debug)]
pub(crate) struct TypeInfo {
    pub ns: String,
    pub imports: BTreeMap<String, String>,
    pub parsed: ParsedType,
}

pub fn declared_methods(text: &str) -> Vec<DeclaredMethod> {
    if !contains_ascii_ic(text.as_bytes(), b"function") {
        return Vec::new();
    }
    let (ns, _) = indexer::imports(text);
    let mut out = Vec::new();
    for parsed in parse_types(text) {
        if parsed.name.is_empty() {
            continue;
        }
        let class_fqn = if ns.is_empty() {
            parsed.name.clone()
        } else {
            format!("{ns}\\{}", parsed.name)
        };
        for (name, start, end) in parsed.methods {
            if name.eq_ignore_ascii_case("__construct") || name.eq_ignore_ascii_case("__destruct") {
                continue;
            }
            out.push(DeclaredMethod {
                class_fqn: class_fqn.clone(),
                name,
                start,
                end,
            });
        }
    }
    out
}

pub fn calls(text: &str) -> Vec<MethodCall> {
    let bytes = text.as_bytes();
    if !bytes.windows(2).any(|w| w == b"->") {
        return Vec::new();
    }
    if !(contains_ascii_ic(bytes, b"app")
        || contains_ascii_ic(bytes, b"resolve")
        || contains_ascii_ic(bytes, b"make"))
    {
        return Vec::new();
    }

    let tokens = tokenize(text, 0, text.len());
    let mut out = Vec::new();
    let mut scopes: Vec<BTreeMap<String, String>> = vec![BTreeMap::new()];
    let mut brace_is_fn: Vec<bool> = Vec::new();
    let mut imports_cache: Option<(String, BTreeMap<String, String>)> = None;

    let mut i = 0;
    while i < tokens.len() {
        match &tokens[i].kind {
            Kind::Open('{') => {
                let is_fn = i > 0 && is_function_header(&tokens, i - 1);
                brace_is_fn.push(is_fn);
                if is_fn {
                    let mut scope = BTreeMap::new();
                    if let Some(parent) = scopes.last() {
                        for var in closure_use_vars(&tokens, i - 1) {
                            if let Some(cls) = parent.get(&var) {
                                scope.insert(var, cls.clone());
                            }
                        }
                    }
                    scopes.push(scope);
                }
            }
            Kind::Close('}') => {
                if brace_is_fn.pop() == Some(true) && scopes.len() > 1 {
                    scopes.pop();
                }
            }
            Kind::Var(var)
                if tokens.get(i + 1).is_some_and(|t| t.kind == Kind::Assign)
                    && !(i > 0
                        && matches!(tokens[i - 1].kind, Kind::ObjectOp | Kind::DoubleColon)) =>
            {
                let assigned = container_rhs_class(&tokens, i + 2);
                if let Some(scope) = scopes.last_mut() {
                    match assigned {
                        Some(cls) => {
                            scope.insert(var.clone(), cls);
                        }
                        None => {
                            scope.remove(var);
                        }
                    }
                }
            }
            Kind::ObjectOp => {
                if let Some(Kind::Ident(method)) = tokens.get(i + 1).map(|t| &t.kind)
                    && tokens.get(i + 2).is_some_and(|t| t.kind == Kind::Open('('))
                    && i > 0
                {
                    let raw_class = match &tokens[i - 1].kind {
                        Kind::Close(')') => matching_open(&tokens, i - 1)
                            .and_then(|open| container_call_class(&tokens, open, i - 1)),
                        Kind::Var(v)
                            if !(i >= 2
                                && matches!(
                                    tokens[i - 2].kind,
                                    Kind::ObjectOp | Kind::DoubleColon
                                )) =>
                        {
                            scopes.last().and_then(|s| s.get(v).cloned())
                        }
                        _ => None,
                    };
                    if let Some(raw) = raw_class {
                        let (ns, imports) =
                            imports_cache.get_or_insert_with(|| indexer::imports(text));
                        if let Some(class_fqn) = resolve_with_imports(text, &raw, ns, imports) {
                            out.push(MethodCall {
                                class_fqn,
                                method: method.clone(),
                                start: tokens[i + 1].start,
                                end: tokens[i + 1].end,
                            });
                        }
                    }
                }
            }
            _ => {}
        }
        i += 1;
    }
    out
}

pub(crate) fn declaring_fqn(
    project: &Project,
    project_map: &[(String, String)],
    type_cache: &mut BTreeMap<String, Option<TypeInfo>>,
    fqn: &str,
    method: &str,
) -> Option<String> {
    let mut queue = VecDeque::new();
    let mut visited = BTreeSet::new();
    queue.push_back(fqn.trim_start_matches('\\').to_owned());

    while let Some(cur_fqn) = queue.pop_front() {
        let clean = cur_fqn.trim_start_matches('\\').to_owned();
        if visited.len() >= MAX_TYPE_HOPS || !visited.insert(clean.clone()) {
            continue;
        }
        let info = type_cache.entry(clean.clone()).or_insert_with(|| {
            let (_, src) = casts::file_of(project, project_map, &clean)?;
            let parsed = parse_type(&src);
            let (file_ns, imports) = indexer::imports(&src);
            let ns = if file_ns.is_empty() {
                clean
                    .rsplit_once('\\')
                    .map(|(n, _)| n.to_owned())
                    .unwrap_or_default()
            } else {
                file_ns
            };
            Some(TypeInfo {
                ns,
                imports,
                parsed,
            })
        });
        let Some(info) = info else {
            continue;
        };
        if info.parsed.method_span(method).is_some() {
            return Some(clean);
        }
        for trait_name in &info.parsed.traits {
            queue.push_back(indexer::resolve(trait_name, &info.ns, &info.imports));
        }
        for parent in &info.parsed.parents {
            queue.push_back(indexer::resolve(parent, &info.ns, &info.imports));
        }
    }
    None
}

fn contains_ascii_ic(haystack: &[u8], needle: &[u8]) -> bool {
    haystack
        .windows(needle.len())
        .any(|w| w.eq_ignore_ascii_case(needle))
}

fn closure_use_vars(tokens: &[Token], before_brace: usize) -> Vec<String> {
    let mut i = before_brace;
    let mut steps = 0usize;
    while steps < 40 {
        match &tokens[i].kind {
            Kind::Ident(w) if w.eq_ignore_ascii_case("function") => return Vec::new(),
            Kind::Close(')') => {
                let Some(open) = matching_open(tokens, i) else {
                    return Vec::new();
                };
                if open
                    .checked_sub(1)
                    .and_then(|k| ident(tokens, k))
                    .is_some_and(|w| w.eq_ignore_ascii_case("use"))
                {
                    return tokens[open + 1..i]
                        .iter()
                        .filter_map(|t| match &t.kind {
                            Kind::Var(v) => Some(v.clone()),
                            _ => None,
                        })
                        .collect();
                }
                i = open;
            }
            Kind::Semicolon | Kind::Open('{') | Kind::Close('}') => return Vec::new(),
            _ => {}
        }
        if i == 0 {
            return Vec::new();
        }
        i -= 1;
        steps += 1;
    }
    Vec::new()
}

fn container_rhs_class(tokens: &[Token], rhs_start: usize) -> Option<String> {
    let mut j = rhs_start;
    while j < tokens.len() && tokens[j].kind != Kind::Semicolon {
        if tokens[j].kind == Kind::Open('(') {
            let close = matching_close(tokens, j);
            if close < tokens.len()
                && tokens
                    .get(close + 1)
                    .is_some_and(|t| t.kind == Kind::Semicolon)
            {
                return container_call_class(tokens, j, close);
            }
        }
        j += 1;
    }
    None
}

fn resolve_with_imports(
    text: &str,
    raw_class: &str,
    ns: &str,
    imports: &BTreeMap<String, String>,
) -> Option<String> {
    if raw_class.eq_ignore_ascii_case("self") || raw_class.eq_ignore_ascii_case("static") {
        let own = crate::scope_of(text).class?;
        return Some(indexer::resolve(&own, ns, imports));
    }
    Some(indexer::resolve(raw_class, ns, imports))
}

fn walk_hierarchy<F>(
    project: &Project,
    project_map: &[(String, String)],
    include_vendor: bool,
    start_fqn: &str,
    mut visit: F,
) where
    F: FnMut(&str, &str, &str, &ParsedType) -> std::ops::ControlFlow<()>,
{
    let mut vendor_map: Option<Vec<(String, String)>> = None;
    let mut queue = VecDeque::new();
    let mut visited = BTreeSet::new();
    queue.push_back(start_fqn.to_owned());

    while let Some(cur_fqn) = queue.pop_front() {
        let clean = cur_fqn.trim_start_matches('\\').to_owned();
        if visited.len() >= MAX_TYPE_HOPS || !visited.insert(clean.clone()) {
            continue;
        }
        let found = if include_vendor {
            read_class_file(project, project_map, &mut vendor_map, &clean)
        } else {
            casts::file_of(project, project_map, &clean)
        };
        let Some((rel_path, src)) = found else {
            continue;
        };
        let parsed = parse_type(&src);
        if visit(&clean, &rel_path, &src, &parsed).is_break() {
            return;
        }
        let (file_ns, imports) = indexer::imports(&src);
        let ns = if file_ns.is_empty() {
            clean
                .rsplit_once('\\')
                .map(|(n, _)| n.to_owned())
                .unwrap_or_default()
        } else {
            file_ns
        };
        for trait_name in parsed.traits {
            queue.push_back(indexer::resolve(&trait_name, &ns, &imports));
        }
        for parent in parsed.parents {
            queue.push_back(indexer::resolve(&parent, &ns, &imports));
        }
    }
}

pub fn members_at(
    project: &Project,
    root: &str,
    text: &str,
    cursor: usize,
) -> Option<(objects::Members, usize)> {
    if cursor > text.len() || !text.is_char_boundary(cursor) {
        return None;
    }
    let bytes = text.as_bytes();
    let mut prefix_start = cursor;
    while prefix_start > 0
        && (bytes[prefix_start - 1].is_ascii_alphanumeric() || bytes[prefix_start - 1] == b'_')
    {
        prefix_start -= 1;
    }
    let arrow_start = arrow_before(text, prefix_start)?;
    let raw_class = receiver_class(text, arrow_start)?;
    let fqn = resolve_class_fqn(text, &raw_class)?;

    let project_map = crate::modules::psr4(project, root);
    let mut combined: Option<objects::Members> = None;
    walk_hierarchy(project, &project_map, true, &fqn, |_, _, src, _| {
        if let Some(members) = objects::read(src) {
            match &mut combined {
                None => combined = Some(members),
                Some(acc) => {
                    for method in members.methods {
                        if !acc
                            .methods
                            .iter()
                            .any(|(n, _, _)| n.eq_ignore_ascii_case(&method.0))
                        {
                            acc.methods.push(method);
                        }
                    }
                    for prop in members.properties {
                        if !acc.properties.iter().any(|(n, _)| n == &prop.0) {
                            acc.properties.push(prop);
                        }
                    }
                }
            }
        }
        std::ops::ControlFlow::Continue(())
    });

    let combined = combined?;
    let has_items = combined.kind == "enum"
        || !combined.properties.is_empty()
        || combined.methods.iter().any(|(_, _, is_static)| !is_static);
    has_items.then_some((combined, prefix_start))
}

pub fn definition(project: &Project, root: &str, text: &str, cursor: usize) -> Option<Location> {
    let (start, end) = eloquent::word_span(text, cursor)?;
    let method = &text[start..end];
    if !text[end..].trim_start().starts_with('(') {
        return None;
    }
    let arrow_start = arrow_before(text, start)?;
    let raw_class = receiver_class(text, arrow_start)?;
    let fqn = resolve_class_fqn(text, &raw_class)?;

    let project_map = crate::modules::psr4(project, root);
    let mut found = None;
    walk_hierarchy(
        project,
        &project_map,
        true,
        &fqn,
        |_, rel_path, src, parsed| {
            if let Some((m_start, m_end)) = parsed.method_span(method) {
                let lines = Lines::new(src);
                found = Some(Location {
                    path: project::join(root, rel_path),
                    range: lines.range(src, m_start, m_end),
                });
                std::ops::ControlFlow::Break(())
            } else {
                std::ops::ControlFlow::Continue(())
            }
        },
    );
    found
}

pub(crate) fn form_request_fields(
    project: &Project,
    root: &str,
    caller_text: &str,
    class_name: &str,
) -> Option<Vec<crate::index::Entry>> {
    let fqn = resolve_class_fqn(caller_text, class_name)?;
    let project_map = crate::modules::psr4(project, root);
    let mut is_request = false;
    let mut files: Vec<(String, String)> = Vec::new();
    walk_hierarchy(
        project,
        &project_map,
        false,
        &fqn,
        |cur_fqn, path, src, parsed| {
            files.push((path.to_owned(), src.to_owned()));
            let (file_ns, imports) = indexer::imports(src);
            let ns = if file_ns.is_empty() {
                cur_fqn
                    .rsplit_once('\\')
                    .map(|(n, _)| n.to_owned())
                    .unwrap_or_default()
            } else {
                file_ns
            };
            is_request |= parsed.parents.iter().any(|parent| {
                let parent = indexer::resolve(parent, &ns, &imports);
                let parent = parent.trim_start_matches('\\');
                parent.eq_ignore_ascii_case("Illuminate\\Foundation\\Http\\FormRequest")
                    || parent.rsplit('\\').next() == Some("FormRequest")
                        && casts::file_of(project, &project_map, parent).is_none()
            });
            std::ops::ControlFlow::Continue(())
        },
    );
    if !is_request {
        return None;
    }
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for (rel_path, src) in &files {
        let Some((start, end)) = method_body_span(src, "rules") else {
            continue;
        };
        let rules = returned_rules(&tokenize(src, start, end));
        let abs_path = project::join(root, rel_path);
        let lines = Lines::new(src);
        for (key, start, end) in rules.keys {
            let field = key.split('.').next().unwrap_or(&key);
            if field.is_empty() || field == "*" || !seen.insert(field.to_owned()) {
                continue;
            }
            out.push(crate::index::Entry::new(
                field.to_owned(),
                Some("validated · FormRequest".to_owned()),
                &abs_path,
                lines.range(src, start, end),
            ));
        }
        if !rules.parent {
            break;
        }
    }
    (!out.is_empty()).then_some(out)
}

#[derive(Default)]
struct ReturnedRules {
    keys: Vec<(String, usize, usize)>,
    parent: bool,
    vars: BTreeSet<String>,
}

fn returned_rules(tokens: &[Token]) -> ReturnedRules {
    let mut own = vec![true; tokens.len()];
    let mut i = 0;
    while i < tokens.len() {
        if ident(tokens, i).is_some_and(|w| w.eq_ignore_ascii_case("function"))
            && let Some(open) = (i + 1..tokens.len()).find(|&k| tokens[k].kind == Kind::Open('{'))
        {
            let close = matching_close(tokens, open).min(tokens.len());
            own[i..close].fill(false);
            i = close;
        }
        i += 1;
    }
    let mut rules = ReturnedRules::default();
    for i in (0..tokens.len()).filter(|&i| own[i]) {
        if ident(tokens, i).is_some_and(|w| w.eq_ignore_ascii_case("return")) {
            rules.expression(tokens, &own, i + 1, statement_end(tokens, i + 1));
        }
    }
    rules
}

fn statement_end(tokens: &[Token], start: usize) -> usize {
    let mut i = start;
    while i < tokens.len() {
        match tokens[i].kind {
            Kind::Semicolon | Kind::Close(_) => return i,
            Kind::Open(_) => i = matching_close(tokens, i),
            _ => {}
        }
        i += 1;
    }
    tokens.len()
}

impl ReturnedRules {
    fn expression(&mut self, tokens: &[Token], own: &[bool], start: usize, end: usize) {
        let mut i = start;
        while i < end {
            let before = (i > start).then(|| &tokens[i - 1].kind);
            match &tokens[i].kind {
                Kind::Open('[') => {
                    let close = matching_close(tokens, i);
                    if !matches!(
                        before,
                        Some(Kind::Var(_) | Kind::Ident(_) | Kind::Close(_) | Kind::Str { .. })
                    ) {
                        self.array(tokens, own, i + 1, close.min(end));
                    }
                    i = close;
                }
                Kind::Open('(') => {
                    let close = matching_close(tokens, i);
                    match before {
                        Some(Kind::Ident(f)) if f.eq_ignore_ascii_case("array") => {
                            self.array(tokens, own, i + 1, close.min(end));
                            i = close;
                        }
                        Some(Kind::Ident(f))
                            if !["array_merge", "array_replace", "array_merge_recursive"]
                                .iter()
                                .any(|m| f.eq_ignore_ascii_case(m)) =>
                        {
                            i = close;
                        }
                        _ => {}
                    }
                }
                Kind::Open(_) => i = matching_close(tokens, i),
                Kind::Ident(w)
                    if w.eq_ignore_ascii_case("parent")
                        && tokens.get(i + 1).map(|t| &t.kind) == Some(&Kind::DoubleColon)
                        && ident(tokens, i + 2)
                            .is_some_and(|m| m.eq_ignore_ascii_case("rules")) =>
                {
                    self.parent = true;
                }
                Kind::Var(name)
                    if !matches!(
                        tokens.get(i + 1).map(|t| &t.kind),
                        Some(Kind::ObjectOp | Kind::Open(_))
                    ) && self.vars.insert(name.clone()) =>
                {
                    self.variable(tokens, own, name);
                }
                _ => {}
            }
            i += 1;
        }
    }

    fn array(&mut self, tokens: &[Token], own: &[bool], start: usize, end: usize) {
        let mut i = start;
        while i < end {
            let mut stop = i;
            while stop < end && tokens[stop].kind != Kind::Comma {
                if matches!(tokens[stop].kind, Kind::Open(_)) {
                    stop = matching_close(tokens, stop);
                }
                stop += 1;
            }
            let stop = stop.min(end);
            match &tokens[i].kind {
                Kind::Str { value, .. }
                    if tokens.get(i + 1).map(|t| &t.kind) == Some(&Kind::DoubleArrow) =>
                {
                    self.keys
                        .push((value.clone(), tokens[i].start, tokens[i].end));
                }
                Kind::Dot => {
                    let value = (i..stop)
                        .find(|&k| tokens[k].kind != Kind::Dot)
                        .unwrap_or(stop);
                    self.expression(tokens, own, value, stop);
                }
                _ => {}
            }
            i = stop + 1;
        }
    }

    fn variable(&mut self, tokens: &[Token], own: &[bool], name: &str) {
        for i in (0..tokens.len()).filter(|&i| own[i]) {
            if !matches!(&tokens[i].kind, Kind::Var(v) if v == name) {
                continue;
            }
            let kind = |k: usize| tokens.get(k).map(|t| &t.kind);
            match (kind(i + 1), kind(i + 2), kind(i + 3), kind(i + 4)) {
                (Some(Kind::Assign), ..) => {
                    self.expression(tokens, own, i + 2, statement_end(tokens, i + 2));
                }
                (Some(Kind::Other), Some(Kind::Assign), ..) => {
                    self.expression(tokens, own, i + 3, statement_end(tokens, i + 3));
                }
                (
                    Some(Kind::Open('[')),
                    Some(Kind::Str { value, .. }),
                    Some(Kind::Close(']')),
                    Some(Kind::Assign),
                ) => self
                    .keys
                    .push((value.clone(), tokens[i + 2].start, tokens[i + 2].end)),
                _ => {}
            }
        }
    }
}

fn method_body_span(text: &str, target: &str) -> Option<(usize, usize)> {
    let tokens = tokenize(text, 0, text.len());
    let at = (0..tokens.len()).find(|&i| {
        ident(&tokens, i).is_some_and(|s| s.eq_ignore_ascii_case("class"))
            && !matches!(
                i.checked_sub(1).map(|k| &tokens[k].kind),
                Some(Kind::DoubleColon)
            )
            && !matches!(
                i.checked_sub(1).map(|k| &tokens[k].kind),
                Some(Kind::Ident(w)) if w.eq_ignore_ascii_case("new")
            )
            && ident(&tokens, i + 1).is_some()
    })?;
    let open = (at + 2..tokens.len()).find(|&k| tokens[k].kind == Kind::Open('{'))?;
    let body_end = matching_close(&tokens, open);
    let mut depth = 0usize;
    let mut j = open;
    while j < body_end {
        match &tokens[j].kind {
            Kind::Open(_) => depth += 1,
            Kind::Close(_) => depth = depth.saturating_sub(1),
            Kind::Ident(f) if depth == 1 && f.eq_ignore_ascii_case("function") => {
                if let Some(name) = ident(&tokens, j + 1) {
                    let mut b = j + 2;
                    while b < body_end
                        && !matches!(tokens[b].kind, Kind::Open('{') | Kind::Semicolon)
                    {
                        if tokens[b].kind == Kind::Open('(') {
                            b = matching_close(&tokens, b);
                        }
                        b += 1;
                    }
                    if tokens.get(b).is_some_and(|t| t.kind == Kind::Open('{')) {
                        let close = matching_close(&tokens, b);
                        if name.eq_ignore_ascii_case(target) {
                            let end = tokens.get(close).map_or(text.len(), |t| t.start);
                            return Some((tokens[b].end, end));
                        }
                        j = close + 1;
                        continue;
                    }
                    j = b + 1;
                    continue;
                }
            }
            _ => {}
        }
        j += 1;
    }
    None
}

fn arrow_before(text: &str, start: usize) -> Option<usize> {
    let trimmed = text[..start].trim_end();
    trimmed
        .strip_suffix("?->")
        .or_else(|| trimmed.strip_suffix("->"))
        .map(str::len)
}

fn receiver_class(text: &str, arrow_start: usize) -> Option<String> {
    let tokens = tokenize(text, 0, arrow_start);
    let last = tokens.len().checked_sub(1)?;
    match &tokens[last].kind {
        Kind::Close(')') => {
            let open = matching_open(&tokens, last)?;
            container_call_class(&tokens, open, last)
        }
        Kind::Var(name) => {
            if last > 0 && matches!(tokens[last - 1].kind, Kind::ObjectOp | Kind::DoubleColon) {
                return None;
            }
            assigned_container_class(&tokens, name)
        }
        _ => None,
    }
}

fn matching_open(tokens: &[Token], close: usize) -> Option<usize> {
    let mut depth = 0usize;
    let mut i = close;
    loop {
        match tokens[i].kind {
            Kind::Close(')') => depth += 1,
            Kind::Open('(') => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
        if i == 0 {
            return None;
        }
        i -= 1;
    }
}

fn matching_close(tokens: &[Token], open: usize) -> usize {
    let mut depth = 0usize;
    for (j, t) in tokens.iter().enumerate().skip(open) {
        match t.kind {
            Kind::Open(_) => depth += 1,
            Kind::Close(_) => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return j;
                }
            }
            _ => {}
        }
    }
    tokens.len()
}

fn ident(tokens: &[Token], i: usize) -> Option<&str> {
    match &tokens.get(i)?.kind {
        Kind::Ident(s) => Some(s),
        _ => None,
    }
}

fn is_container_callee(tokens: &[Token], open: usize) -> bool {
    let Some(name_idx) = open.checked_sub(1) else {
        return false;
    };
    let Some(name) = ident(tokens, name_idx) else {
        return false;
    };
    let short_name = name.trim_start_matches('\\');
    if short_name.eq_ignore_ascii_case("app") || short_name.eq_ignore_ascii_case("resolve") {
        let prev = name_idx.checked_sub(1).map(|k| &tokens[k].kind);
        return !matches!(prev, Some(Kind::ObjectOp | Kind::DoubleColon))
            && !matches!(
                prev,
                Some(Kind::Ident(w)) if w.eq_ignore_ascii_case("function") || w.eq_ignore_ascii_case("new")
            );
    }
    if !(name.eq_ignore_ascii_case("make") || name.eq_ignore_ascii_case("makeWith")) {
        return false;
    }
    let Some(op_idx) = name_idx.checked_sub(1) else {
        return false;
    };
    match &tokens[op_idx].kind {
        Kind::DoubleColon => op_idx
            .checked_sub(1)
            .and_then(|k| ident(tokens, k))
            .is_some_and(|cls| {
                cls.rsplit('\\')
                    .next()
                    .is_some_and(|s| s.eq_ignore_ascii_case("app"))
            }),
        Kind::ObjectOp => {
            let Some(recv_idx) = op_idx.checked_sub(1) else {
                return false;
            };
            match &tokens[recv_idx].kind {
                Kind::Var(v) => v == "app" || v == "container",
                Kind::Ident(prop) => {
                    prop == "app"
                        && recv_idx
                            .checked_sub(1)
                            .is_some_and(|k| tokens[k].kind == Kind::ObjectOp)
                }
                Kind::Close(')') => {
                    let Some(recv_open) = matching_open(tokens, recv_idx) else {
                        return false;
                    };
                    recv_open
                        .checked_sub(1)
                        .and_then(|k| ident(tokens, k))
                        .is_some_and(|callee| {
                            let s = callee.trim_start_matches('\\');
                            s.eq_ignore_ascii_case("app") || s.eq_ignore_ascii_case("getInstance")
                        })
                }
                _ => false,
            }
        }
        _ => false,
    }
}

fn container_call_class(tokens: &[Token], open: usize, close: usize) -> Option<String> {
    if !is_container_callee(tokens, open) {
        return None;
    }
    let mut arg_end = close;
    let mut depth = 0usize;
    for (i, t) in tokens.iter().enumerate().take(close).skip(open + 1) {
        match t.kind {
            Kind::Open(_) => depth += 1,
            Kind::Close(_) => depth = depth.saturating_sub(1),
            Kind::Comma if depth == 0 => {
                arg_end = i;
                break;
            }
            _ => {}
        }
    }
    let arg = &tokens[open + 1..arg_end];
    if arg.len() == 3
        && let Kind::Ident(cls) = &arg[0].kind
        && arg[1].kind == Kind::DoubleColon
        && matches!(&arg[2].kind, Kind::Ident(k) if k.eq_ignore_ascii_case("class"))
    {
        return Some(cls.clone());
    }
    None
}

fn enclosing_function_start(tokens: &[Token]) -> usize {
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
                        && is_function_header(tokens, prev)
                    {
                        return i + 1;
                    }
                }
            }
            _ => {}
        }
    }
    0
}

fn is_function_header(tokens: &[Token], before_brace: usize) -> bool {
    let mut i = before_brace;
    let mut steps = 0usize;
    while steps < 40 {
        match &tokens[i].kind {
            Kind::Ident(w) if w.eq_ignore_ascii_case("function") => return true,
            Kind::Close(')') => {
                let Some(open) = matching_open(tokens, i) else {
                    return false;
                };
                i = open;
            }
            Kind::Semicolon | Kind::Open('{') | Kind::Close('}') => return false,
            _ => {}
        }
        if i == 0 {
            return false;
        }
        i -= 1;
        steps += 1;
    }
    false
}

fn assigned_container_class(tokens: &[Token], var_name: &str) -> Option<String> {
    let start = enclosing_function_start(tokens);
    let mut found = None;
    let mut i = start;
    while i + 3 < tokens.len() {
        if matches!(&tokens[i].kind, Kind::Var(v) if v == var_name)
            && tokens[i + 1].kind == Kind::Assign
            && !(i > 0 && matches!(tokens[i - 1].kind, Kind::ObjectOp | Kind::DoubleColon))
        {
            found = container_rhs_class(tokens, i + 2);
        }
        i += 1;
    }
    found
}

fn resolve_class_fqn(text: &str, raw_class: &str) -> Option<String> {
    let (ns, imports) = indexer::imports(text);
    resolve_with_imports(text, raw_class, &ns, &imports)
}

fn vendor_psr4(project: &Project) -> Vec<(String, String)> {
    let Ok(text) = project.read_file("vendor/composer/autoload_psr4.php") else {
        return Vec::new();
    };
    parse_autoload_psr4(&text)
}

fn parse_autoload_psr4(text: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for line in text.lines() {
        let Some((left, right)) = line.split_once("=>") else {
            continue;
        };
        let Some(ns) = quoted_string(left) else {
            continue;
        };
        let ns = ns.replace("\\\\", "\\");
        if ns.is_empty() {
            continue;
        }
        for (marker, base) in [("$vendorDir . ", "vendor/"), ("$baseDir . ", "")] {
            let mut rest = right;
            while let Some(at) = rest.find(marker) {
                let after = &rest[at + marker.len()..];
                if let Some(path) = quoted_string(after) {
                    let trimmed = path.trim_start_matches('/').trim_end_matches('/');
                    let dir = if trimmed.is_empty() {
                        base.to_owned()
                    } else {
                        format!("{base}{trimmed}/")
                    };
                    out.push((ns.clone(), dir));
                }
                rest = after;
            }
        }
    }
    out.sort_by_key(|a| std::cmp::Reverse(a.0.len()));
    out
}

fn quoted_string(s: &str) -> Option<String> {
    let start = s.find('\'')?;
    let rest = &s[start + 1..];
    let mut out = String::new();
    let mut chars = rest.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => {
                if let Some(next) = chars.next() {
                    if next == '\'' || next == '\\' {
                        out.push(next);
                    } else {
                        out.push('\\');
                        out.push(next);
                    }
                }
            }
            '\'' => return Some(out),
            _ => out.push(c),
        }
    }
    None
}

fn read_class_file(
    project: &Project,
    project_map: &[(String, String)],
    vendor_map: &mut Option<Vec<(String, String)>>,
    fqn: &str,
) -> Option<(String, String)> {
    if let Some(found) = casts::file_of(project, project_map, fqn) {
        return Some(found);
    }
    let map = vendor_map.get_or_insert_with(|| vendor_psr4(project));
    casts::file_of(project, map, fqn)
}

#[derive(Clone, Debug, Default)]
pub(crate) struct ParsedType {
    pub name: String,
    pub parents: Vec<String>,
    pub traits: Vec<String>,
    pub methods: Vec<(String, usize, usize)>,
}

impl ParsedType {
    pub(crate) fn method_span(&self, name: &str) -> Option<(usize, usize)> {
        self.methods
            .iter()
            .find(|(m, _, _)| m.eq_ignore_ascii_case(name))
            .map(|(_, s, e)| (*s, *e))
    }
}

fn parse_type(text: &str) -> ParsedType {
    parse_types(text).into_iter().next().unwrap_or_default()
}

fn parse_types(text: &str) -> Vec<ParsedType> {
    let tokens = tokenize(text, 0, text.len());
    let mut types = Vec::new();
    let mut at = 0usize;
    while at < tokens.len() {
        let is_type_kw = ident(&tokens, at).is_some_and(|s| {
            s.eq_ignore_ascii_case("class")
                || s.eq_ignore_ascii_case("interface")
                || s.eq_ignore_ascii_case("trait")
                || s.eq_ignore_ascii_case("enum")
        });
        let prev = at.checked_sub(1).map(|k| &tokens[k].kind);
        let is_class_const = matches!(prev, Some(Kind::DoubleColon));
        let is_anon = matches!(prev, Some(Kind::Ident(w)) if w.eq_ignore_ascii_case("new"));
        if !is_type_kw || is_class_const || is_anon {
            at += 1;
            continue;
        }
        let Some(name) = ident(&tokens, at + 1) else {
            at += 1;
            continue;
        };
        if name.eq_ignore_ascii_case("extends") || name.eq_ignore_ascii_case("implements") {
            at += 1;
            continue;
        }
        let mut out = ParsedType {
            name: name.to_owned(),
            ..Default::default()
        };
        let mut i = at + 2;
        while i < tokens.len() && tokens[i].kind != Kind::Open('{') {
            if ident(&tokens, i).is_some_and(|s| s.eq_ignore_ascii_case("extends")) {
                i += 1;
                while i < tokens.len()
                    && tokens[i].kind != Kind::Open('{')
                    && !ident(&tokens, i).is_some_and(|s| s.eq_ignore_ascii_case("implements"))
                {
                    if let Some(p) = ident(&tokens, i) {
                        out.parents.push(p.to_owned());
                    }
                    i += 1;
                }
                continue;
            }
            i += 1;
        }
        if i >= tokens.len() {
            types.push(out);
            break;
        }
        let body_end = matching_close(&tokens, i);
        let mut depth = 0usize;
        let mut j = i;
        while j < body_end {
            match &tokens[j].kind {
                Kind::Open(_) => depth += 1,
                Kind::Close(_) => depth = depth.saturating_sub(1),
                Kind::Ident(w) if depth == 1 && w.eq_ignore_ascii_case("use") => {
                    j += 1;
                    while j < body_end
                        && !matches!(tokens[j].kind, Kind::Semicolon | Kind::Open('{'))
                    {
                        if let Some(t) = ident(&tokens, j) {
                            out.traits.push(t.to_owned());
                        }
                        j += 1;
                    }
                    if tokens.get(j).is_some_and(|t| t.kind == Kind::Open('{')) {
                        j = matching_close(&tokens, j) + 1;
                        continue;
                    }
                }
                Kind::Ident(f) if depth == 1 && f.eq_ignore_ascii_case("function") => {
                    let mut name_idx = j + 1;
                    if let Some(tok) = tokens.get(name_idx)
                        && tok.kind == Kind::Other
                        && text.get(tok.start..tok.end) == Some("&")
                    {
                        name_idx += 1;
                    }
                    if let Some(mname) = ident(&tokens, name_idx) {
                        out.methods.push((
                            mname.to_owned(),
                            tokens[name_idx].start,
                            tokens[name_idx].end,
                        ));
                        let mut b = name_idx + 1;
                        while b < body_end
                            && !matches!(tokens[b].kind, Kind::Open('{') | Kind::Semicolon)
                        {
                            if tokens[b].kind == Kind::Open('(') {
                                b = matching_close(&tokens, b);
                            }
                            b += 1;
                        }
                        if tokens.get(b).is_some_and(|t| t.kind == Kind::Open('{')) {
                            j = matching_close(&tokens, b) + 1;
                            continue;
                        }
                        j = b + 1;
                        continue;
                    }
                }
                _ => {}
            }
            j += 1;
        }
        types.push(out);
        at = body_end + 1;
    }
    types
}

#[cfg(test)]
mod tests {
    use super::*;
    use openidea_plugin::mock::MockHost;

    fn project() -> Project {
        openidea_plugin::host::projects().unwrap().remove(0)
    }

    #[test]
    fn resolves_direct_app_resolve_and_make_calls() {
        let host = MockHost::install();
        host.add_file(
            "composer.json",
            r#"{"autoload":{"psr-4":{"App\\":"app/"}}}"#,
        );
        host.add_file(
            "app/Services/OrderService.php",
            "<?php\nnamespace App\\Services;\nclass OrderService\n{\n    public function process(int $id): void {}\n}\n",
        );
        let p = project();
        let cases = [
            "<?php\nuse App\\Services\\OrderService;\napp(OrderService::class)->process(1);\n",
            "<?php\nuse App\\Services\\OrderService;\napp(OrderService::class, ['x' => foo()])->process(1);\n",
            "<?php\nuse App\\Services\\OrderService;\napp(OrderService::class)\n    ?->process(1);\n",
            "<?php\nuse App\\Services\\OrderService;\nresolve(OrderService::class)->process(1);\n",
            "<?php\nuse App\\Services\\OrderService;\nuse Illuminate\\Support\\Facades\\App;\nApp::make(OrderService::class)->process(1);\n",
            "<?php\nuse App\\Services\\OrderService;\napp()->makeWith(OrderService::class, ['a' => 1])->process(1);\n",
            "<?php\nuse App\\Services\\OrderService;\n$this->app->make(OrderService::class)->process(1);\n",
            "<?php\n\\app(\\App\\Services\\OrderService::class)->process(1);\n",
        ];
        for src in cases {
            let cursor = src.find("process").unwrap() + 2;
            let loc = definition(&p, "/project", src, cursor).expect(src);
            assert_eq!(loc.path, "/project/app/Services/OrderService.php");
            assert_eq!(loc.range.start.line, 4);
        }
    }

    #[test]
    fn resolves_local_variable_assigned_from_container() {
        let host = MockHost::install();
        host.add_file(
            "composer.json",
            r#"{"autoload":{"psr-4":{"App\\":"app/"}}}"#,
        );
        host.add_file(
            "app/Services/LogService.php",
            "<?php\nnamespace App\\Services;\nclass LogService\n{\n    public function record(): void {}\n}\n",
        );
        let p = project();
        let src = "<?php\nuse App\\Services\\LogService;\nclass C {\n    public function handle() {\n        $svc = app(LogService::class);\n        $svc->record();\n    }\n}\n";
        let cursor = src.find("record").unwrap() + 1;
        let loc = definition(&p, "/project", src, cursor).expect("local variable jump");
        assert_eq!(loc.path, "/project/app/Services/LogService.php");
        assert_eq!(loc.range.start.line, 4);
    }

    #[test]
    fn follows_inheritance_traits_interfaces_and_vendor_psr4() {
        let host = MockHost::install();
        host.add_file(
            "composer.json",
            r#"{"require":{"nwidart/laravel-modules":"^10.0"},"autoload":{"psr-4":{"App\\":"app/"}}}"#,
        );
        host.add_file(
            "Modules/Billing/Services/BaseBilling.php",
            "<?php\nnamespace Modules\\Billing\\Services;\nuse Modules\\Billing\\Traits\\Auditable;\nabstract class BaseBilling\n{\n    use Auditable;\n    public function charge(): void {}\n}\n",
        );
        host.add_file(
            "Modules/Billing/Traits/Auditable.php",
            "<?php\nnamespace Modules\\Billing\\Traits;\ntrait Auditable\n{\n    public function writeAudit(): void {}\n}\n",
        );
        host.add_file(
            "Modules/Billing/Services/InvoiceService.php",
            "<?php\nnamespace Modules\\Billing\\Services;\nclass InvoiceService extends BaseBilling {}\n",
        );
        host.add_file(
            "app/Contracts/Mailer.php",
            "<?php\nnamespace App\\Contracts;\ninterface Mailer\n{\n    public function deliver(): void;\n}\n",
        );
        host.add_file(
            "vendor/composer/autoload_psr4.php",
            "<?php\nreturn array(\n    'Acme\\\\Sdk\\\\' => array($vendorDir . '/acme/sdk/src'),\n);\n",
        );
        host.add_file(
            "vendor/acme/sdk/src/Client.php",
            "<?php\nnamespace Acme\\Sdk;\nclass Client\n{\n    public function ping(): bool { return true; }\n}\n",
        );
        let p = project();

        let inherited = "<?php\nuse Modules\\Billing\\Services\\InvoiceService;\napp(InvoiceService::class)->charge();\n";
        let loc = definition(
            &p,
            "/project",
            inherited,
            inherited.find("charge").unwrap() + 1,
        )
        .expect("inherited method");
        assert_eq!(
            loc.path,
            "/project/Modules/Billing/Services/BaseBilling.php"
        );
        assert_eq!(loc.range.start.line, 6);

        let from_trait = "<?php\nuse Modules\\Billing\\Services\\InvoiceService;\napp(InvoiceService::class)->writeAudit();\n";
        let loc = definition(
            &p,
            "/project",
            from_trait,
            from_trait.find("writeAudit").unwrap() + 1,
        )
        .expect("trait method");
        assert_eq!(loc.path, "/project/Modules/Billing/Traits/Auditable.php");
        assert_eq!(loc.range.start.line, 4);

        let contract = "<?php\nuse App\\Contracts\\Mailer;\nresolve(Mailer::class)->deliver();\n";
        let loc = definition(
            &p,
            "/project",
            contract,
            contract.find("deliver").unwrap() + 1,
        )
        .expect("interface method");
        assert_eq!(loc.path, "/project/app/Contracts/Mailer.php");
        assert_eq!(loc.range.start.line, 4);

        let vendor = "<?php\nuse Acme\\Sdk\\Client;\napp(Client::class)->ping();\n";
        let loc = definition(&p, "/project", vendor, vendor.find("ping").unwrap() + 1)
            .expect("vendor psr4 method");
        assert_eq!(loc.path, "/project/vendor/acme/sdk/src/Client.php");
        assert_eq!(loc.range.start.line, 4);
    }

    #[test]
    fn ignores_non_method_positions_and_missing_methods() {
        let host = MockHost::install();
        host.add_file(
            "composer.json",
            r#"{"autoload":{"psr-4":{"App\\":"app/"}}}"#,
        );
        host.add_file(
            "app/Services/OrderService.php",
            "<?php\nnamespace App\\Services;\nclass OrderService\n{\n    public function process(): void {}\n}\n",
        );
        let p = project();
        let src = "<?php\nuse App\\Services\\OrderService;\napp(OrderService::class)->process();\n";
        assert!(
            definition(
                &p,
                "/project",
                src,
                src.find("OrderService::class").unwrap() + 2
            )
            .is_none()
        );
        let missing =
            "<?php\nuse App\\Services\\OrderService;\napp(OrderService::class)->missingMethod();\n";
        assert!(
            definition(
                &p,
                "/project",
                missing,
                missing.find("missingMethod").unwrap() + 2
            )
            .is_none()
        );
    }

    #[test]
    fn extracts_declared_methods_across_types_and_skips_nested_bodies() {
        let src = r#"<?php
namespace App\Services;

class OrderService
{
    public function __construct() {}
    public function __destruct() {}
    public function &byRef(): array
    {
        $anon = new class {
            public function ignored() {}
        };
        $fn = function () {
            return 1;
        };
        return [];
    }
    public function fulfill(): void {}
}

interface Mailer
{
    public function deliver(): void;
}

trait Auditable
{
    public function record(): void {}
}

enum Status: string
{
    case Open = 'open';
    public function label(): string { return 'Open'; }
}
"#;
        let methods: Vec<(String, String)> = declared_methods(src)
            .into_iter()
            .map(|m| (m.class_fqn, m.name))
            .collect();
        assert_eq!(
            methods,
            [
                ("App\\Services\\OrderService".into(), "byRef".into()),
                ("App\\Services\\OrderService".into(), "fulfill".into()),
                ("App\\Services\\Mailer".into(), "deliver".into()),
                ("App\\Services\\Auditable".into(), "record".into()),
                ("App\\Services\\Status".into(), "label".into()),
            ]
        );
    }

    #[test]
    fn extracts_container_calls_with_scopes_closures_and_no_chain_leak() {
        let src = r#"<?php
namespace App\Http\Controllers;

use App\Services\OrderService;
use App\Services\LogService;
use Illuminate\Support\Facades\App;

class OrderController
{
    public function store(): void
    {
        app(OrderService::class)->first()->second();
        app(OrderService::class)?->nullable();
        resolve(OrderService::class)->viaResolve();
        App::make(OrderService::class)->viaFacade();
        app()->make(OrderService::class)->viaAppMake();
        app()->makeWith(OrderService::class, ['a' => 1])->viaMakeWith();
        $this->app->make(OrderService::class)->viaProp();
        \app(\App\Services\LogService::class)->viaFqn();
        app(self::class)->viaSelf();

        $svc = app(OrderService::class);
        $svc->fromVar();

        $closure = function () use ($svc) {
            $svc->fromClosure();
        };

        $isolated = function () {
            $svc->shouldNotMatch();
        };

        $svc = new \stdClass();
        $svc->afterReassign();
    }

    public function other(): void
    {
        $svc->fromOtherMethod();
    }
}
"#;
        let found: Vec<(String, String)> = calls(src)
            .into_iter()
            .map(|c| (c.class_fqn, c.method))
            .collect();
        assert_eq!(
            found,
            [
                ("App\\Services\\OrderService".into(), "first".into()),
                ("App\\Services\\OrderService".into(), "nullable".into()),
                ("App\\Services\\OrderService".into(), "viaResolve".into()),
                ("App\\Services\\OrderService".into(), "viaFacade".into()),
                ("App\\Services\\OrderService".into(), "viaAppMake".into()),
                ("App\\Services\\OrderService".into(), "viaMakeWith".into()),
                ("App\\Services\\OrderService".into(), "viaProp".into()),
                ("App\\Services\\LogService".into(), "viaFqn".into()),
                (
                    "App\\Http\\Controllers\\OrderController".into(),
                    "viaSelf".into()
                ),
                ("App\\Services\\OrderService".into(), "fromVar".into()),
                ("App\\Services\\OrderService".into(), "fromClosure".into()),
            ]
        );
    }

    #[test]
    fn completes_members_with_inheritance_traits_and_ignores_strings() {
        let host = MockHost::install();
        host.add_file(
            "composer.json",
            r#"{"require":{"nwidart/laravel-modules":"^10.0"},"autoload":{"psr-4":{"App\\":"app/"}}}"#,
        );
        host.add_file(
            "app/Services/OrderService.php",
            "<?php\nnamespace App\\Services;\nclass OrderService\n{\n    public string $channel = 'web';\n    public function __construct(public readonly int $retries = 1) {}\n    public function fulfill(string $sn): void {}\n    public static function helper(): void {}\n    protected function internal(): void {}\n    private function secret(): void {}\n}\n",
        );
        host.add_file(
            "app/Contracts/Mailer.php",
            "<?php\nnamespace App\\Contracts;\ninterface Mailer\n{\n    public function deliver(string $to): void;\n}\n",
        );
        host.add_file(
            "Modules/Billing/Services/BaseBilling.php",
            "<?php\nnamespace Modules\\Billing\\Services;\nuse Modules\\Billing\\Traits\\Auditable;\nabstract class BaseBilling\n{\n    use Auditable;\n    public function charge(int $amount): void {}\n    public function summary(): string { return 'base'; }\n}\n",
        );
        host.add_file(
            "Modules/Billing/Traits/Auditable.php",
            "<?php\nnamespace Modules\\Billing\\Traits;\ntrait Auditable\n{\n    public function writeAudit(string $event): void {}\n}\n",
        );
        host.add_file(
            "Modules/Billing/Services/InvoiceService.php",
            "<?php\nnamespace Modules\\Billing\\Services;\nclass InvoiceService extends BaseBilling\n{\n    public function summary(): string { return 'child'; }\n}\n",
        );
        let p = project();

        let direct = "<?php\nuse App\\Services\\OrderService;\napp(OrderService::class)->";
        let (m, start) = members_at(&p, "/project", direct, direct.len()).expect("direct members");
        assert_eq!(start, direct.len());
        assert_eq!(
            m.properties
                .iter()
                .map(|(n, _)| n.as_str())
                .collect::<Vec<_>>(),
            ["channel", "retries"]
        );
        let instance_methods: Vec<&str> = m
            .methods
            .iter()
            .filter(|(_, _, s)| !s)
            .map(|(n, _, _)| n.as_str())
            .collect();
        assert_eq!(instance_methods, ["fulfill"]);

        let prefix = "<?php\nuse App\\Services\\OrderService;\napp(OrderService::class)->ful";
        let (_, start) = members_at(&p, "/project", prefix, prefix.len()).expect("prefix members");
        assert_eq!(&prefix[start..], "ful");

        let nullable = "<?php\nuse App\\Services\\OrderService;\napp(OrderService::class)?->";
        assert!(members_at(&p, "/project", nullable, nullable.len()).is_some());

        let via_resolve = "<?php\nuse App\\Contracts\\Mailer;\nresolve(Mailer::class)->";
        let (m, _) =
            members_at(&p, "/project", via_resolve, via_resolve.len()).expect("resolve interface");
        assert_eq!(
            m.methods
                .iter()
                .map(|(n, _, _)| n.as_str())
                .collect::<Vec<_>>(),
            ["deliver"]
        );

        let via_facade = "<?php\nuse App\\Services\\OrderService;\nuse Illuminate\\Support\\Facades\\App;\nApp::make(OrderService::class)->";
        assert!(members_at(&p, "/project", via_facade, via_facade.len()).is_some());

        let inherited = "<?php\nuse Modules\\Billing\\Services\\InvoiceService;\n$svc = app(InvoiceService::class);\n$svc->";
        let (m, _) =
            members_at(&p, "/project", inherited, inherited.len()).expect("module inheritance");
        let names: Vec<&str> = m.methods.iter().map(|(n, _, _)| n.as_str()).collect();
        assert_eq!(names, ["summary", "charge", "writeAudit"]);
        assert_eq!(m.methods[0].1, "(): string");

        let in_string = "<?php\n'app(OrderService::class)->'";
        assert!(members_at(&p, "/project", in_string, in_string.len() - 1).is_none());
    }

    #[test]
    fn resolves_v11_module_container_definition_and_members_via_modules_psr4() {
        let host = MockHost::install();
        host.add_file(
            "composer.json",
            r#"{"require":{"nwidart/laravel-modules":"^11.0"},"autoload":{"psr-4":{"App\\":"app/"}}}"#,
        );
        host.add_file("modules_statuses.json", r#"{"Billing":true}"#);
        host.add_file(
            "Modules/Billing/composer.json",
            r#"{"autoload":{"psr-4":{"Modules\\Billing\\":"app/"}}}"#,
        );
        host.add_file(
            "Modules/Billing/app/Services/Charge.php",
            "<?php\nnamespace Modules\\Billing\\Services;\nclass Charge\n{\n    public function run(): void {}\n}\n",
        );
        let p = project();
        let call = "<?php\nuse Modules\\Billing\\Services\\Charge;\napp(Charge::class)->run();";
        let loc = definition(&p, "/project", call, call.find("run").unwrap() + 1)
            .expect("v11 module definition");
        assert_eq!(loc.path, "/project/Modules/Billing/app/Services/Charge.php");
        assert_eq!(loc.range.start.line, 4);

        let complete = "<?php\nuse Modules\\Billing\\Services\\Charge;\napp(Charge::class)->";
        let (m, _) =
            members_at(&p, "/project", complete, complete.len()).expect("v11 module completion");
        assert_eq!(
            m.methods
                .iter()
                .map(|(n, _, _)| n.as_str())
                .collect::<Vec<_>>(),
            ["run"]
        );
    }
}
