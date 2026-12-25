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

pub(crate) fn project_psr4_map(project: &Project) -> Vec<(String, String)> {
    project_psr4(project)
}

/// Extract non-constructor/destructor method declarations from classes, interfaces,
/// traits, and enums in `text`.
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

/// Extract container-resolved method calls (`app(Foo::class)->bar()`,
/// `resolve(Foo::class)->bar()`, `App::make(Foo::class)->bar()`, `app()->make(...)`,
/// `$this->app->make(...)`, and local `$svc = app(Foo::class); $svc->bar()`).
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

/// Walk `fqn` and its project-local traits/parents (never `vendor/`) to find the type
/// that declares `method`.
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

fn rhs_class(tokens: &[Token], rhs_start: usize, include_storage: bool) -> Option<String> {
    let mut j = rhs_start;
    while j < tokens.len() && tokens[j].kind != Kind::Semicolon {
        if tokens[j].kind == Kind::Open('(') {
            let close = matching_close(tokens, j);
            if close < tokens.len()
                && tokens
                    .get(close + 1)
                    .is_some_and(|t| t.kind == Kind::Semicolon)
            {
                return container_call_class(tokens, j, close).or_else(|| {
                    include_storage
                        .then(|| storage_adapter_call(tokens, j))
                        .flatten()
                });
            }
        }
        j += 1;
    }
    None
}

fn container_rhs_class(tokens: &[Token], rhs_start: usize) -> Option<String> {
    rhs_class(tokens, rhs_start, false)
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

fn is_eloquent_base(fqn: &str) -> bool {
    matches!(
        fqn.trim_start_matches('\\'),
        "Illuminate\\Database\\Eloquent\\Model"
            | "Illuminate\\Foundation\\Auth\\User"
            | "Illuminate\\Database\\Eloquent\\Relations\\Pivot"
            | "Illuminate\\Database\\Eloquent\\Relations\\MorphPivot"
    )
}

/// Collect public instance methods and properties from `fqn` and its traits/parents.
/// When `stop_at_eloquent_base` is `true`, only project PSR-4 files are read and vendor
/// Eloquent base classes are skipped so models contribute only project-defined members.
pub(crate) fn collect_members(
    project: &Project,
    fqn: &str,
    stop_at_eloquent_base: bool,
) -> Option<objects::Members> {
    let project_map = project_psr4(project);
    let mut vendor_map: Option<Vec<(String, String)>> = None;
    let mut queue = VecDeque::new();
    let mut visited = BTreeSet::new();
    let mut combined: Option<objects::Members> = None;
    queue.push_back(fqn.to_owned());

    while let Some(cur_fqn) = queue.pop_front() {
        let clean = cur_fqn.trim_start_matches('\\').to_owned();
        if stop_at_eloquent_base && is_eloquent_base(&clean) {
            continue;
        }
        if visited.len() >= MAX_TYPE_HOPS || !visited.insert(clean.clone()) {
            continue;
        }
        let found = if stop_at_eloquent_base {
            casts::file_of(project, &project_map, &clean)
        } else {
            read_class_file(project, &project_map, &mut vendor_map, &clean)
        };
        let Some((_, src)) = found else {
            continue;
        };
        if let Some(members) = objects::read(&src) {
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
        let parsed = parse_type(&src);
        let (ns, imports) = indexer::imports(&src);
        let ns = if ns.is_empty() {
            clean
                .rsplit_once('\\')
                .map(|(n, _)| n.to_owned())
                .unwrap_or_default()
        } else {
            ns
        };
        for trait_name in parsed.traits {
            queue.push_back(indexer::resolve(&trait_name, &ns, &imports));
        }
        for parent in parsed.parents {
            queue.push_back(indexer::resolve(&parent, &ns, &imports));
        }
    }

    combined
}

fn property_span(text: &str, name: &str) -> Option<(usize, usize)> {
    let tokens = tokenize(text, 0, text.len());
    let mut depth = 0usize;
    let mut i = 0;
    while i < tokens.len() {
        match &tokens[i].kind {
            Kind::Open('{') => {
                depth += 1;
            }
            Kind::Close('}') => {
                depth = depth.saturating_sub(1);
            }
            Kind::Ident(w) if depth == 1 && w.eq_ignore_ascii_case("function") => {
                if ident(&tokens, i + 1).is_some_and(|n| n == "__construct")
                    && let Some(open) = tokens
                        .iter()
                        .skip(i + 2)
                        .position(|t| t.kind == Kind::Open('('))
                {
                    let open = i + 2 + open;
                    let close = matching_close(&tokens, open);
                    let mut p = open + 1;
                    while p < close {
                        if ident(&tokens, p).is_some_and(|m| m.eq_ignore_ascii_case("public")) {
                            let mut q = p + 1;
                            while q < close {
                                if let Kind::Var(v) = &tokens[q].kind {
                                    if v == name {
                                        let start = tokens[q].start + 1;
                                        return Some((start, tokens[q].end));
                                    }
                                    break;
                                }
                                q += 1;
                            }
                        }
                        p += 1;
                    }
                    i = close;
                }
            }
            Kind::Ident(w) if depth == 1 && w.eq_ignore_ascii_case("public") => {
                let mut j = i + 1;
                while let Some(word) = ident(&tokens, j) {
                    if matches!(word, "function" | "const" | "static") {
                        break;
                    }
                    j += 1;
                }
                if ident(&tokens, i + 1) != Some("function")
                    && let Some(Kind::Var(v)) = tokens.get(j).map(|t| &t.kind)
                    && v == name
                {
                    let start = tokens[j].start + 1;
                    return Some((start, tokens[j].end));
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

fn project_file_of(
    project: &Project,
    project_map: &[(String, String)],
    fqn: &str,
) -> Option<(String, String)> {
    let clean = fqn.trim_start_matches('\\');
    if let Some(found) = casts::file_of(project, project_map, clean) {
        return Some(found);
    }
    // nwidart/laravel-modules v11 places module classes under Modules/<Mod>/app/...
    if let Some(rest) = clean.strip_prefix("Modules\\")
        && let Some((module, tail)) = rest.split_once('\\')
        && !tail.starts_with("app\\")
    {
        let rel = format!("Modules/{module}/app/{}.php", tail.replace('\\', "/"));
        if let Ok(src) = project.read_file(&rel) {
            return Some((rel, src));
        }
    }
    None
}

pub(crate) fn file_for_fqn(project: &Project, fqn: &str) -> Option<(String, String)> {
    project_file_of(project, &project_psr4(project), fqn)
}

/// Resolve validated rule keys (with source locations) when `class_name` in `caller_text`
/// is a `FormRequest` subclass.
pub(crate) fn form_request_fields(
    project: &Project,
    root: &str,
    caller_text: &str,
    class_name: &str,
) -> Option<Vec<crate::index::Entry>> {
    let fqn = resolve_class_fqn(caller_text, class_name)?;
    let project_map = project_psr4(project);
    let (rel_path, src) = project_file_of(project, &project_map, &fqn)?;

    let mut queue = VecDeque::new();
    let mut visited = BTreeSet::new();
    let mut is_form_request = false;
    queue.push_back((fqn.clone(), src.clone()));
    while let Some((cur_fqn, cur_src)) = queue.pop_front() {
        let clean = cur_fqn.trim_start_matches('\\').to_owned();
        if visited.len() >= 4 || !visited.insert(clean.clone()) {
            continue;
        }
        let parsed = parse_type(&cur_src);
        let (ns, imports) = indexer::imports(&cur_src);
        let ns = if ns.is_empty() {
            clean
                .rsplit_once('\\')
                .map(|(n, _)| n.to_owned())
                .unwrap_or_default()
        } else {
            ns
        };
        for parent in parsed.parents {
            let parent_fqn = indexer::resolve(&parent, &ns, &imports);
            let short = parent_fqn.rsplit('\\').next().unwrap_or(&parent_fqn);
            if short == "FormRequest" {
                is_form_request = true;
                break;
            }
            if let Some((_, p_src)) = project_file_of(project, &project_map, &parent_fqn) {
                queue.push_back((parent_fqn, p_src));
            }
        }
        if is_form_request {
            break;
        }
    }
    if !is_form_request {
        return None;
    }

    let (_, _, _, b_start, b_end) = method_bodies(&src)
        .into_iter()
        .find(|(name, _, _, _, _)| name.eq_ignore_ascii_case("rules"))?;
    let abs_path = project::join(root, &rel_path);
    let lines = Lines::new(&src);
    let tokens = tokenize(&src, b_start, b_end);
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for key in crate::php::array_keys(&tokens) {
        let field = key.path.split('.').next().unwrap_or(&key.path);
        if field.is_empty() || field == "*" || !seen.insert(field.to_owned()) {
            continue;
        }
        out.push(crate::index::Entry::new(
            field.to_owned(),
            Some("validated · FormRequest".to_owned()),
            &abs_path,
            lines.range(&src, key.start, key.end),
        ));
    }
    Some(out)
}

fn method_bodies(text: &str) -> Vec<(String, usize, usize, usize, usize)> {
    let tokens = tokenize(text, 0, text.len());
    let mut out = Vec::new();
    let mut at = 0usize;
    while at < tokens.len() {
        let is_type_kw = ident(&tokens, at)
            .is_some_and(|s| s.eq_ignore_ascii_case("class") || s.eq_ignore_ascii_case("trait"));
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
        let Some(open) = (at + 2..tokens.len()).find(|&k| tokens[k].kind == Kind::Open('{')) else {
            break;
        };
        let body_end = matching_close(&tokens, open);
        let mut depth = 0usize;
        let mut j = open;
        while j < body_end {
            match &tokens[j].kind {
                Kind::Open(_) => depth += 1,
                Kind::Close(_) => depth = depth.saturating_sub(1),
                Kind::Ident(f) if depth == 1 && f.eq_ignore_ascii_case("function") => {
                    let mut k = j;
                    let mut public = true;
                    while k > open {
                        k -= 1;
                        match ident(&tokens, k) {
                            Some(w)
                                if w.eq_ignore_ascii_case("private")
                                    || w.eq_ignore_ascii_case("protected") =>
                            {
                                public = false;
                            }
                            Some(w)
                                if w.eq_ignore_ascii_case("public")
                                    || w.eq_ignore_ascii_case("static")
                                    || w.eq_ignore_ascii_case("final")
                                    || w.eq_ignore_ascii_case("abstract") => {}
                            _ => break,
                        }
                    }
                    let mut name_idx = j + 1;
                    if let Some(tok) = tokens.get(name_idx)
                        && tok.kind == Kind::Other
                        && text.get(tok.start..tok.end) == Some("&")
                    {
                        name_idx += 1;
                    }
                    if let Some(mname) = ident(&tokens, name_idx) {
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
                            let close = matching_close(&tokens, b);
                            if public {
                                let b_start = tokens[b].end;
                                let b_end = tokens.get(close).map_or(text.len(), |t| t.start);
                                if b_end > b_start {
                                    out.push((
                                        mname.to_owned(),
                                        tokens[name_idx].start,
                                        tokens[name_idx].end,
                                        b_start,
                                        b_end,
                                    ));
                                }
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
        at = body_end + 1;
    }
    out
}

pub(crate) fn relation_target_fqn(src: &str, owner_fqn: &str, method_name: &str) -> Option<String> {
    let (ns, imports) = indexer::imports(src);
    let clean = owner_fqn.trim_start_matches('\\');
    let ns = if ns.is_empty() {
        clean
            .rsplit_once('\\')
            .map(|(n, _)| n.to_owned())
            .unwrap_or_default()
    } else {
        ns
    };
    for (name, _, _, b_start, b_end) in method_bodies(src) {
        if !name.eq_ignore_ascii_case(method_name) {
            continue;
        }
        let (_, target) = crate::index::relation_of_raw(&src[b_start..b_end])?;
        let raw = target?;
        return Some(if raw == "self" || raw == "static" {
            clean.to_owned()
        } else {
            indexer::resolve(&raw, &ns, &imports)
        });
    }
    None
}

pub(crate) fn collect_model_columns(
    project: &Project,
    root: &str,
    fqn: &str,
    relation_names: &BTreeSet<String>,
    seed: Option<(&str, &str)>,
) -> Vec<crate::index::Entry> {
    let project_map = project_psr4(project);
    let root_fqn = fqn.trim_start_matches('\\').to_owned();
    let mut queue = VecDeque::new();
    let mut visited = BTreeSet::new();
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    queue.push_back(root_fqn.clone());

    while let Some(cur_fqn) = queue.pop_front() {
        let clean = cur_fqn.trim_start_matches('\\').to_owned();
        if is_eloquent_base(&clean) {
            continue;
        }
        if visited.len() >= MAX_TYPE_HOPS || !visited.insert(clean.clone()) {
            continue;
        }
        let (abs_path, src) = match casts::file_of(project, &project_map, &clean) {
            Some((rel_path, src)) => (project::join(root, &rel_path), src),
            None if clean == root_fqn => match seed {
                Some((seed_abs, seed_src)) => (seed_abs.to_owned(), seed_src.to_owned()),
                None => continue,
            },
            None => continue,
        };
        let lines = Lines::new(&src);
        let mut push = |name: String, detail: String, start: usize, end: usize| {
            let lower = name.to_ascii_lowercase();
            if name.is_empty() || !seen.insert(lower) {
                return;
            }
            out.push(crate::index::Entry::new(
                name,
                Some(detail),
                &abs_path,
                lines.range(&src, start, end),
            ));
        };
        for (name, ty, off) in eloquent::phpdoc_properties(&src) {
            if relation_names.contains(&name.to_ascii_lowercase()) {
                continue;
            }
            let len = name.len();
            push(name, format!("{ty} · @property"), off, off + len);
        }
        for (name, off) in eloquent::fillable_fields(&src) {
            let len = name.len();
            push(name, "fillable".to_owned(), off, off + len);
        }
        for (name, expr, off) in eloquent::cast_fields(&src) {
            let len = name.len();
            push(name, format!("cast · {expr}"), off, off + len);
        }
        for (name, label, off) in eloquent::attribute_list_fields(&src) {
            let len = name.len();
            push(name, label.to_owned(), off, off + len);
        }
        if let Some(members) = objects::read(&src) {
            for (name, ty) in members.properties {
                if let Some((start, end)) = property_span(&src, &name) {
                    let detail = if ty.is_empty() {
                        "property".to_owned()
                    } else {
                        ty
                    };
                    push(name, detail, start, end);
                }
            }
        }
        let parsed = parse_type(&src);
        let (ns, imports) = indexer::imports(&src);
        let ns = if ns.is_empty() {
            clean
                .rsplit_once('\\')
                .map(|(n, _)| n.to_owned())
                .unwrap_or_default()
        } else {
            ns
        };
        for trait_name in parsed.traits {
            queue.push_back(indexer::resolve(&trait_name, &ns, &imports));
        }
        for parent in parsed.parents {
            queue.push_back(indexer::resolve(&parent, &ns, &imports));
        }
    }
    out
}

pub(crate) fn collect_model_accessors(
    project: &Project,
    root: &str,
    fqn: &str,
    seed: Option<(&str, &str)>,
) -> Vec<crate::index::Entry> {
    let project_map = project_psr4(project);
    let root_fqn = fqn.trim_start_matches('\\').to_owned();
    let mut queue = VecDeque::new();
    let mut visited = BTreeSet::new();
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    queue.push_back(root_fqn.clone());

    while let Some(cur_fqn) = queue.pop_front() {
        let clean = cur_fqn.trim_start_matches('\\').to_owned();
        if is_eloquent_base(&clean) {
            continue;
        }
        if visited.len() >= MAX_TYPE_HOPS || !visited.insert(clean.clone()) {
            continue;
        }
        let (abs_path, src) = match casts::file_of(project, &project_map, &clean) {
            Some((rel_path, src)) => (project::join(root, &rel_path), src),
            None if clean == root_fqn => match seed {
                Some((seed_abs, seed_src)) => (seed_abs.to_owned(), seed_src.to_owned()),
                None => continue,
            },
            None => continue,
        };
        let lines = Lines::new(&src);
        for (name, detail, off) in eloquent::model_accessors(&src) {
            if seen.insert(name.to_ascii_lowercase()) {
                let end = src[off..]
                    .find(|c: char| !(c.is_alphanumeric() || c == '_'))
                    .map_or(src.len(), |i| off + i);
                out.push(crate::index::Entry::new(
                    name,
                    Some(detail),
                    &abs_path,
                    lines.range(&src, off, end),
                ));
            }
        }
        let parsed = parse_type(&src);
        let (ns, imports) = indexer::imports(&src);
        let ns = if ns.is_empty() {
            clean
                .rsplit_once('\\')
                .map(|(n, _)| n.to_owned())
                .unwrap_or_default()
        } else {
            ns
        };
        for trait_name in parsed.traits {
            queue.push_back(indexer::resolve(&trait_name, &ns, &imports));
        }
        for parent in parsed.parents {
            queue.push_back(indexer::resolve(&parent, &ns, &imports));
        }
    }
    out
}

/// Extract `@property` columns for a model from `_ide_helper_models.php` without
/// building a full-file line index.
pub(crate) fn ide_helper_model_columns(
    project: &Project,
    root: &str,
    fqn: &str,
    short: &str,
    relation_names: &BTreeSet<String>,
) -> Vec<crate::index::Entry> {
    let Ok(text) = project.read_file("_ide_helper_models.php") else {
        return Vec::new();
    };
    let props = eloquent::ide_helper_properties(&text, fqn, short);
    let Some((_, _, first_off)) = props.first() else {
        return Vec::new();
    };
    let abs_path = project::join(root, "_ide_helper_models.php");
    let first_off = (*first_off).min(text.len());
    let mut cur_byte = text[..first_off].rfind('\n').map_or(0, |i| i + 1);
    let mut cur_line = text[..cur_byte].bytes().filter(|&b| b == b'\n').count() as u32;
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for (name, ty, off) in props {
        if name.is_empty()
            || relation_names.contains(&name.to_ascii_lowercase())
            || !seen.insert(name.to_ascii_lowercase())
        {
            continue;
        }
        let start = off.min(text.len());
        if start < cur_byte {
            cur_byte = text[..start].rfind('\n').map_or(0, |i| i + 1);
            cur_line = text[..cur_byte].bytes().filter(|&b| b == b'\n').count() as u32;
        } else {
            let newlines = text[cur_byte..start]
                .bytes()
                .filter(|&b| b == b'\n')
                .count() as u32;
            if newlines > 0 {
                cur_line += newlines;
                cur_byte = text[..start].rfind('\n').map_or(0, |i| i + 1);
            }
        }
        let col_start = text[cur_byte..start]
            .chars()
            .map(|c| c.len_utf16() as u32)
            .sum();
        let col_end = col_start + name.chars().map(|c| c.len_utf16() as u32).sum::<u32>();
        let range = openidea_plugin::Range::new(
            openidea_plugin::Position::new(cur_line, col_start),
            openidea_plugin::Position::new(cur_line, col_end),
        );
        out.push(crate::index::Entry::new(
            name,
            Some(format!("{ty} · _ide_helper_models")),
            &abs_path,
            range,
        ));
    }
    out
}

pub(crate) fn collect_model_relations(
    project: &Project,
    root: &str,
    fqn: &str,
) -> Vec<(String, String, Option<String>, Location)> {
    let project_map = project_psr4(project);
    let root_fqn = fqn.trim_start_matches('\\').to_owned();
    let mut queue = VecDeque::new();
    let mut visited = BTreeSet::new();
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    queue.push_back(root_fqn.clone());

    while let Some(cur_fqn) = queue.pop_front() {
        let clean = cur_fqn.trim_start_matches('\\').to_owned();
        if is_eloquent_base(&clean) {
            continue;
        }
        if visited.len() >= MAX_TYPE_HOPS || !visited.insert(clean.clone()) {
            continue;
        }
        let Some((rel_path, src)) = casts::file_of(project, &project_map, &clean) else {
            continue;
        };
        let abs_path = project::join(root, &rel_path);
        let lines = Lines::new(&src);
        let (ns, imports) = indexer::imports(&src);
        let ns = if ns.is_empty() {
            clean
                .rsplit_once('\\')
                .map(|(n, _)| n.to_owned())
                .unwrap_or_default()
        } else {
            ns
        };
        for (mname, m_start, m_end, b_start, b_end) in method_bodies(&src) {
            let lower = mname.to_ascii_lowercase();
            if seen.contains(&lower) {
                continue;
            }
            let Some((kind, raw_target)) = crate::index::relation_of_raw(&src[b_start..b_end])
            else {
                continue;
            };
            seen.insert(lower);
            let target = raw_target.map(|raw| {
                if raw == "self" || raw == "static" {
                    root_fqn.clone()
                } else {
                    indexer::resolve(&raw, &ns, &imports)
                }
            });
            out.push((
                mname,
                kind,
                target,
                Location {
                    path: abs_path.clone(),
                    range: lines.range(&src, m_start, m_end),
                },
            ));
        }
        let parsed = parse_type(&src);
        for trait_name in parsed.traits {
            queue.push_back(indexer::resolve(&trait_name, &ns, &imports));
        }
        for parent in parsed.parents {
            queue.push_back(indexer::resolve(&parent, &ns, &imports));
        }
    }
    out
}

/// Find a method, public/promoted property, `@property` PHPDoc entry, or `$fillable`
/// field declaration by walking `fqn` and its traits/parents.
pub(crate) fn find_member_in_fqn(
    project: &Project,
    root: &str,
    fqn: &str,
    member: &str,
    stop_at_eloquent_base: bool,
) -> Option<Location> {
    let project_map = project_psr4(project);
    let mut vendor_map: Option<Vec<(String, String)>> = None;
    let mut queue = VecDeque::new();
    let mut visited = BTreeSet::new();
    queue.push_back(fqn.to_owned());

    while let Some(cur_fqn) = queue.pop_front() {
        let clean = cur_fqn.trim_start_matches('\\').to_owned();
        if stop_at_eloquent_base && is_eloquent_base(&clean) {
            continue;
        }
        if visited.len() >= MAX_TYPE_HOPS || !visited.insert(clean.clone()) {
            continue;
        }
        let found = if stop_at_eloquent_base {
            casts::file_of(project, &project_map, &clean)
        } else {
            read_class_file(project, &project_map, &mut vendor_map, &clean)
        };
        let Some((rel_path, src)) = found else {
            continue;
        };
        let parsed = parse_type(&src);
        let span = parsed
            .method_span(member)
            .or_else(|| property_span(&src, member))
            .or_else(|| {
                eloquent::phpdoc_properties(&src)
                    .into_iter()
                    .find(|(n, _, _)| n == member)
                    .map(|(n, _, off)| (off, off + n.len()))
            })
            .or_else(|| {
                eloquent::fillable_fields(&src)
                    .into_iter()
                    .find(|(n, _)| n == member)
                    .map(|(n, off)| (off, off + n.len()))
            })
            .or_else(|| {
                eloquent::cast_fields(&src)
                    .into_iter()
                    .find(|(n, _, _)| n == member)
                    .map(|(n, _, off)| (off, off + n.len()))
            })
            .or_else(|| {
                eloquent::model_accessors(&src)
                    .into_iter()
                    .find(|(n, _, _)| n == member)
                    .and_then(|(_, _, off)| {
                        let end = src[off..]
                            .find(|c: char| !(c.is_alphanumeric() || c == '_'))
                            .map_or(src.len(), |i| off + i);
                        Some((off, end))
                    })
            });
        if let Some((m_start, m_end)) = span {
            let lines = Lines::new(&src);
            return Some(Location {
                path: project::join(root, &rel_path),
                range: lines.range(&src, m_start, m_end),
            });
        }
        let (ns, imports) = indexer::imports(&src);
        let ns = if ns.is_empty() {
            clean
                .rsplit_once('\\')
                .map(|(n, _)| n.to_owned())
                .unwrap_or_default()
        } else {
            ns
        };
        for trait_name in parsed.traits {
            queue.push_back(indexer::resolve(&trait_name, &ns, &imports));
        }
        for parent in parsed.parents {
            queue.push_back(indexer::resolve(&parent, &ns, &imports));
        }
    }
    None
}

pub(crate) fn is_eloquent_class(project: &Project, fqn: &str, src: &str) -> bool {
    let project_map = project_psr4(project);
    let mut queue = VecDeque::new();
    let mut visited = BTreeSet::new();
    queue.push_back((fqn.to_owned(), src.to_owned()));
    while let Some((cur_fqn, cur_src)) = queue.pop_front() {
        let clean = cur_fqn.trim_start_matches('\\').to_owned();
        if visited.len() >= 8 || !visited.insert(clean.clone()) {
            continue;
        }
        if crate::index::parse_class(&cur_src).is_some_and(|c| crate::index::is_model(&c)) {
            return true;
        }
        let parsed = parse_type(&cur_src);
        let (ns, imports) = indexer::imports(&cur_src);
        let ns = if ns.is_empty() {
            clean
                .rsplit_once('\\')
                .map(|(n, _)| n.to_owned())
                .unwrap_or_default()
        } else {
            ns
        };
        for parent in parsed.parents {
            let parent_fqn = indexer::resolve(&parent, &ns, &imports);
            let short = parent_fqn.rsplit('\\').next().unwrap_or(&parent_fqn);
            if is_eloquent_base(&parent_fqn)
                || matches!(
                    short,
                    "Model" | "Authenticatable" | "Pivot" | "MorphPivot" | "User"
                )
                || short.ends_with("Model")
            {
                return true;
            }
            if let Some((_, p_src)) = casts::file_of(project, &project_map, &parent_fqn) {
                queue.push_back((parent_fqn, p_src));
            }
        }
    }
    false
}

/// Resolve a class name referenced in `caller_text` via Composer PSR-4 and confirm
/// it inherits from an Eloquent model base (walking up to 8 project-local hops).
/// Returns `(fqn, rel_path, source)`.
pub(crate) fn resolve_project_model(
    project: &Project,
    caller_text: &str,
    class_name: &str,
) -> Option<(String, String, String)> {
    let fqn = resolve_class_fqn(caller_text, class_name)?;
    let project_map = project_psr4(project);
    let (rel_path, src) = project_file_of(project, &project_map, &fqn)?;
    is_eloquent_class(project, &fqn, &src).then_some((fqn, rel_path, src))
}

/// Resolve public members (instance methods, properties, enum cases) for completion
/// right after `->` / `?->` on a container-resolved expression or local variable:
/// `app(Foo::class)->`, `resolve(Foo::class)->`, `App::make(Foo::class)->`,
/// `app()->make(Foo::class)->`, `$this->app->make(Foo::class)->`, or `$svc = app(Foo::class); $svc->`.
pub fn members_at(
    project: &Project,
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

    let combined = collect_members(project, &fqn, false)?;
    let has_items = combined.kind == "enum"
        || !combined.properties.is_empty()
        || combined.methods.iter().any(|(_, _, is_static)| !is_static);
    has_items.then_some((combined, prefix_start))
}

/// Resolve Go to Definition for method calls on container-resolved classes:
/// `app(Foo::class)->bar()`, `resolve(Foo::class)->bar()`, `App::make(Foo::class)->bar()`,
/// `app()->make(Foo::class)->bar()`, and local `$svc = app(Foo::class); $svc->bar()`.
pub fn definition(project: &Project, root: &str, text: &str, cursor: usize) -> Option<Location> {
    let (start, end) = eloquent::word_span(text, cursor)?;
    let method = &text[start..end];
    if !text[end..].trim_start().starts_with('(') {
        return None;
    }
    let arrow_start = arrow_before(text, start)?;
    let raw_class = receiver_class(text, arrow_start)?;
    let fqn = resolve_class_fqn(text, &raw_class)?;

    let project_map = project_psr4(project);
    let mut vendor_map: Option<Vec<(String, String)>> = None;

    let mut queue = VecDeque::new();
    let mut visited = BTreeSet::new();
    queue.push_back(fqn);

    while let Some(cur_fqn) = queue.pop_front() {
        let clean = cur_fqn.trim_start_matches('\\').to_owned();
        if visited.len() >= MAX_TYPE_HOPS || !visited.insert(clean.clone()) {
            continue;
        }
        let Some((rel_path, src)) = read_class_file(project, &project_map, &mut vendor_map, &clean)
        else {
            continue;
        };
        let parsed = parse_type(&src);
        if let Some((m_start, m_end)) = parsed.method_span(method) {
            let lines = Lines::new(&src);
            return Some(Location {
                path: project::join(root, &rel_path),
                range: lines.range(&src, m_start, m_end),
            });
        }
        let (ns, imports) = indexer::imports(&src);
        let ns = if ns.is_empty() {
            clean
                .rsplit_once('\\')
                .map(|(n, _)| n.to_owned())
                .unwrap_or_default()
        } else {
            ns
        };
        for trait_name in parsed.traits {
            queue.push_back(indexer::resolve(&trait_name, &ns, &imports));
        }
        for parent in parsed.parents {
            queue.push_back(indexer::resolve(&parent, &ns, &imports));
        }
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

fn storage_adapter_call(tokens: &[Token], open: usize) -> Option<String> {
    let name_idx = open.checked_sub(1)?;
    let name = ident(tokens, name_idx)?;
    if !(name.eq_ignore_ascii_case("disk")
        || name.eq_ignore_ascii_case("drive")
        || name.eq_ignore_ascii_case("cloud")
        || name.eq_ignore_ascii_case("build"))
    {
        return None;
    }
    let op_idx = name_idx.checked_sub(1)?;
    if tokens[op_idx].kind != Kind::DoubleColon {
        return None;
    }
    let cls = ident(tokens, op_idx.checked_sub(1)?)?;
    let short = cls.rsplit('\\').next().unwrap_or(cls);
    short
        .eq_ignore_ascii_case("storage")
        .then(|| "\\Illuminate\\Filesystem\\FilesystemAdapter".to_owned())
}

fn receiver_class(text: &str, arrow_start: usize) -> Option<String> {
    let tokens = tokenize(text, 0, arrow_start);
    let last = tokens.len().checked_sub(1)?;
    match &tokens[last].kind {
        Kind::Close(')') => {
            let open = matching_open(&tokens, last)?;
            container_call_class(&tokens, open, last)
                .or_else(|| storage_adapter_call(&tokens, open))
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
            found = rhs_class(tokens, i + 2, true);
        }
        i += 1;
    }
    found
}

pub(crate) fn resolve_property_type(
    project: &Project,
    fqn: &str,
    prop_name: &str,
) -> Option<String> {
    resolve_property_type_seeded(project, fqn, prop_name, None)
}

pub(crate) fn resolve_property_type_seeded(
    project: &Project,
    fqn: &str,
    prop_name: &str,
    seed_src: Option<&str>,
) -> Option<String> {
    let project_map = project_psr4(project);
    let root_fqn = fqn.trim_start_matches('\\').to_owned();
    let mut queue = VecDeque::new();
    let mut visited = BTreeSet::new();
    queue.push_back(root_fqn.clone());

    while let Some(cur_fqn) = queue.pop_front() {
        let clean = cur_fqn.trim_start_matches('\\').to_owned();
        if is_eloquent_base(&clean) {
            continue;
        }
        if visited.len() >= MAX_TYPE_HOPS || !visited.insert(clean.clone()) {
            continue;
        }
        let src = match casts::file_of(project, &project_map, &clean) {
            Some((_, src)) => src,
            None if clean == root_fqn => match seed_src {
                Some(s) => s.to_owned(),
                None => continue,
            },
            None => continue,
        };
        let (ns, imports) = indexer::imports(&src);
        let ns = if ns.is_empty() {
            clean
                .rsplit_once('\\')
                .map(|(n, _)| n.to_owned())
                .unwrap_or_default()
        } else {
            ns
        };
        if let Some(raw_ty) = property_type_in_source(&src, prop_name) {
            return Some(resolve_type_name(&raw_ty, &clean, &ns, &imports));
        }
        let parsed = parse_type(&src);
        for trait_name in parsed.traits {
            queue.push_back(indexer::resolve(&trait_name, &ns, &imports));
        }
        for parent in parsed.parents {
            queue.push_back(indexer::resolve(&parent, &ns, &imports));
        }
    }
    None
}

pub(crate) fn resolve_method_return_type(
    project: &Project,
    fqn: &str,
    method_name: &str,
) -> Option<(String, bool)> {
    let project_map = project_psr4(project);
    let mut queue = VecDeque::new();
    let mut visited = BTreeSet::new();
    queue.push_back(fqn.trim_start_matches('\\').to_owned());

    while let Some(cur_fqn) = queue.pop_front() {
        let clean = cur_fqn.trim_start_matches('\\').to_owned();
        if is_eloquent_base(&clean) {
            continue;
        }
        if visited.len() >= MAX_TYPE_HOPS || !visited.insert(clean.clone()) {
            continue;
        }
        let Some((_, src)) = casts::file_of(project, &project_map, &clean) else {
            continue;
        };
        let (ns, imports) = indexer::imports(&src);
        let ns = if ns.is_empty() {
            clean
                .rsplit_once('\\')
                .map(|(n, _)| n.to_owned())
                .unwrap_or_default()
        } else {
            ns
        };
        if let Some((raw_ty, many)) = method_return_type_in_source(&src, method_name) {
            return Some((resolve_type_name(&raw_ty, &clean, &ns, &imports), many));
        }
        let parsed = parse_type(&src);
        for trait_name in parsed.traits {
            queue.push_back(indexer::resolve(&trait_name, &ns, &imports));
        }
        for parent in parsed.parents {
            queue.push_back(indexer::resolve(&parent, &ns, &imports));
        }
    }
    None
}

fn resolve_type_name(
    raw: &str,
    own_fqn: &str,
    ns: &str,
    imports: &BTreeMap<String, String>,
) -> String {
    let clean = raw.trim().trim_start_matches('?');
    if matches!(
        clean.to_ascii_lowercase().as_str(),
        "self" | "static" | "$this"
    ) {
        return own_fqn.trim_start_matches('\\').to_owned();
    }
    indexer::resolve(clean, ns, imports)
}

fn pick_class_type(raw: &str) -> Option<(String, bool)> {
    for part in raw.split('|') {
        let clean = part.trim().trim_start_matches('?');
        if clean.is_empty() {
            continue;
        }
        if let Some(elem) = clean.strip_suffix("[]")
            && let Some((cls, _)) = pick_class_type(elem)
        {
            return Some((cls, true));
        }
        if let Some(lt) = clean.find('<')
            && let Some(gt) = clean.rfind('>')
            && gt > lt
        {
            let outer = clean[..lt].trim().rsplit('\\').next().unwrap_or("");
            if matches!(
                outer.to_ascii_lowercase().as_str(),
                "collection"
                    | "array"
                    | "iterable"
                    | "list"
                    | "paginator"
                    | "lengthawarepaginator"
                    | "simplepaginator"
                    | "cursorpaginator"
                    | "lazycollection"
            ) {
                let inner = &clean[lt + 1..gt];
                let last_arg = inner.rsplit(',').next().unwrap_or(inner).trim();
                if let Some((cls, _)) = pick_class_type(last_arg) {
                    return Some((cls, true));
                }
            }
            if outer.eq_ignore_ascii_case("builder") {
                let inner = &clean[lt + 1..gt];
                let first_arg = inner.split(',').next().unwrap_or(inner).trim();
                if let Some((cls, _)) = pick_class_type(first_arg) {
                    return Some((cls, false));
                }
            }
            continue;
        }
        if matches!(
            clean.to_ascii_lowercase().as_str(),
            "null"
                | "void"
                | "never"
                | "mixed"
                | "bool"
                | "boolean"
                | "true"
                | "false"
                | "int"
                | "integer"
                | "float"
                | "double"
                | "string"
                | "array"
                | "object"
                | "callable"
                | "iterable"
                | "resource"
        ) {
            continue;
        }
        let short = clean.rsplit('\\').next().unwrap_or(clean);
        if short.chars().next().is_some_and(char::is_uppercase)
            || matches!(
                clean.to_ascii_lowercase().as_str(),
                "self" | "static" | "$this"
            )
        {
            return Some((clean.to_owned(), false));
        }
    }
    None
}

fn docblock_tag_value(text: &str, before_byte: usize, tag: &str) -> Option<String> {
    let prefix = text.get(..before_byte)?;
    let header_start = prefix.rfind(['}', ';', '{']).map_or(0, |i| i + 1);
    let pre = &prefix[header_start..];
    let doc_open = pre.rfind("/**")?;
    let doc_close = pre[doc_open..].find("*/")?;
    let doc = &pre[doc_open..doc_open + doc_close + 2];
    for line in doc.lines() {
        let trimmed = line.trim();
        if let Some(at) = trimmed.find(tag) {
            let rest = trimmed[at + tag.len()..].trim();
            if !rest.is_empty() {
                return Some(rest.to_owned());
            }
        }
    }
    None
}

fn property_type_in_source(text: &str, prop_name: &str) -> Option<String> {
    let tokens = tokenize(text, 0, text.len());
    let mut depth = 0usize;
    let mut i = 0;
    while i < tokens.len() {
        match &tokens[i].kind {
            Kind::Open('{') => depth += 1,
            Kind::Close('}') => depth = depth.saturating_sub(1),
            Kind::Ident(w) if depth == 1 && w.eq_ignore_ascii_case("function") => {
                if ident(&tokens, i + 1).is_some_and(|n| n == "__construct")
                    && let Some(off) = tokens
                        .iter()
                        .skip(i + 2)
                        .position(|t| t.kind == Kind::Open('('))
                {
                    let open = i + 2 + off;
                    let close = matching_close(&tokens, open);
                    let mut p = open + 1;
                    while p < close {
                        if let Kind::Var(v) = &tokens[p].kind
                            && v == prop_name
                        {
                            let mut start = p;
                            while start > open + 1
                                && !matches!(tokens[start - 1].kind, Kind::Comma | Kind::Open('('))
                            {
                                start -= 1;
                            }
                            let ty_str = text[tokens[start].start..tokens[p].start]
                                .split_whitespace()
                                .filter(|w| {
                                    !matches!(
                                        w.to_ascii_lowercase().as_str(),
                                        "public" | "protected" | "private" | "readonly" | "static"
                                    )
                                })
                                .collect::<Vec<_>>()
                                .join(" ");
                            if let Some((cls, false)) = pick_class_type(&ty_str) {
                                return Some(cls);
                            }
                        }
                        p += 1;
                    }
                    i = close;
                }
            }
            Kind::Var(v) if depth == 1 && v == prop_name => {
                let mut start = i;
                while start > 0
                    && !matches!(
                        tokens[start - 1].kind,
                        Kind::Semicolon | Kind::Open('{') | Kind::Close('}')
                    )
                {
                    start -= 1;
                }
                let ty_str = text[tokens[start].start..tokens[i].start]
                    .split_whitespace()
                    .filter(|w| {
                        !matches!(
                            w.to_ascii_lowercase().as_str(),
                            "public" | "protected" | "private" | "readonly" | "static" | "var"
                        )
                    })
                    .collect::<Vec<_>>()
                    .join(" ");
                if let Some((cls, false)) = pick_class_type(&ty_str) {
                    return Some(cls);
                }
                if let Some(val) = docblock_tag_value(text, tokens[start].start, "@var ")
                    && let Some((cls, false)) =
                        pick_class_type(val.split_whitespace().next().unwrap_or(""))
                {
                    return Some(cls);
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

fn method_return_type_in_source(text: &str, method_name: &str) -> Option<(String, bool)> {
    let tokens = tokenize(text, 0, text.len());
    let mut depth = 0usize;
    let mut i = 0;
    while i < tokens.len() {
        match &tokens[i].kind {
            Kind::Open('{') => depth += 1,
            Kind::Close('}') => depth = depth.saturating_sub(1),
            Kind::Ident(w) if depth == 1 && w.eq_ignore_ascii_case("function") => {
                let mut name_idx = i + 1;
                if let Some(tok) = tokens.get(name_idx)
                    && tok.kind == Kind::Other
                    && text.get(tok.start..tok.end) == Some("&")
                {
                    name_idx += 1;
                }
                if ident(&tokens, name_idx).is_some_and(|n| n.eq_ignore_ascii_case(method_name)) {
                    let mut k = name_idx + 1;
                    while k < tokens.len() && tokens[k].kind != Kind::Open('(') {
                        k += 1;
                    }
                    if k < tokens.len() {
                        let close = matching_close(&tokens, k);
                        let mut ret_start = None;
                        let mut b = close + 1;
                        while b < tokens.len()
                            && !matches!(tokens[b].kind, Kind::Open('{') | Kind::Semicolon)
                        {
                            if tokens[b].kind == Kind::Colon && ret_start.is_none() {
                                ret_start = Some(tokens[b].end);
                            }
                            b += 1;
                        }
                        if let Some(doc_ret) =
                            docblock_tag_value(text, tokens[i].start, "@return ")
                            && let Some((cls, many)) = pick_class_type(&doc_ret)
                            && (many || ret_start.is_none())
                        {
                            return Some((cls, many));
                        }
                        if let Some(rs) = ret_start
                            && let Some(end_tok) = tokens.get(b)
                        {
                            let raw = text[rs..end_tok.start].trim();
                            if let Some(found) = pick_class_type(raw) {
                                return Some(found);
                            }
                        }
                        if let Some(doc_ret) =
                            docblock_tag_value(text, tokens[i].start, "@return ")
                            && let Some(found) = pick_class_type(&doc_ret)
                        {
                            return Some(found);
                        }
                        return None;
                    }
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

pub(crate) fn resolve_class_fqn(text: &str, raw_class: &str) -> Option<String> {
    let (ns, imports) = indexer::imports(text);
    resolve_with_imports(text, raw_class, &ns, &imports)
}

fn project_psr4(project: &Project) -> Vec<(String, String)> {
    let composer = project.read_file("composer.json").unwrap_or_default();
    let mut map = casts::psr4(&composer);
    if !map.iter().any(|(ns, _)| ns == "App\\") {
        map.push(("App\\".to_owned(), "app/".to_owned()));
    }
    if (composer.contains("nwidart/laravel-modules")
        || project.exists("modules_statuses.json").unwrap_or(false))
        && !map.iter().any(|(ns, _)| ns == "Modules\\")
    {
        map.push(("Modules\\".to_owned(), "Modules/".to_owned()));
    }
    map.sort_by_key(|a| std::cmp::Reverse(a.0.len()));
    map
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
        let (m, start) = members_at(&p, direct, direct.len()).expect("direct members");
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
        let (_, start) = members_at(&p, prefix, prefix.len()).expect("prefix members");
        assert_eq!(&prefix[start..], "ful");

        let nullable = "<?php\nuse App\\Services\\OrderService;\napp(OrderService::class)?->";
        assert!(members_at(&p, nullable, nullable.len()).is_some());

        let via_resolve = "<?php\nuse App\\Contracts\\Mailer;\nresolve(Mailer::class)->";
        let (m, _) = members_at(&p, via_resolve, via_resolve.len()).expect("resolve interface");
        assert_eq!(
            m.methods
                .iter()
                .map(|(n, _, _)| n.as_str())
                .collect::<Vec<_>>(),
            ["deliver"]
        );

        let via_facade = "<?php\nuse App\\Services\\OrderService;\nuse Illuminate\\Support\\Facades\\App;\nApp::make(OrderService::class)->";
        assert!(members_at(&p, via_facade, via_facade.len()).is_some());

        let inherited = "<?php\nuse Modules\\Billing\\Services\\InvoiceService;\n$svc = app(InvoiceService::class);\n$svc->";
        let (m, _) = members_at(&p, inherited, inherited.len()).expect("module inheritance");
        let names: Vec<&str> = m.methods.iter().map(|(n, _, _)| n.as_str()).collect();
        assert_eq!(names, ["summary", "charge", "writeAudit"]);
        assert_eq!(m.methods[0].1, "(): string");

        let in_string = "<?php\n'app(OrderService::class)->'";
        assert!(members_at(&p, in_string, in_string.len() - 1).is_none());
    }

    #[test]
    fn resolves_storage_disk_to_filesystem_adapter() {
        let host = MockHost::install();
        host.add_file(
            "vendor/composer/autoload_psr4.php",
            "<?php\n$vendorDir = dirname(__DIR__);\n$baseDir = dirname($vendorDir);\nreturn array(\n    'Illuminate\\\\Filesystem\\\\' => array($vendorDir . '/laravel/framework/src/Illuminate/Filesystem'),\n);\n",
        );
        host.add_file(
            "vendor/laravel/framework/src/Illuminate/Filesystem/FilesystemAdapter.php",
            "<?php\nnamespace Illuminate\\Filesystem;\nclass FilesystemAdapter\n{\n    public function url($path): string { return ''; }\n    public function temporaryUrl($path, $expiration, array $options = []): string { return ''; }\n}\n",
        );
        let p = project();

        let direct = "<?php\nuse Illuminate\\Support\\Facades\\Storage;\nStorage::disk($disk)->url($filename);";
        let loc = definition(&p, "/project", direct, direct.find("url").unwrap() + 1)
            .expect("direct Storage::disk()->url()");
        assert_eq!(
            loc.path,
            "/project/vendor/laravel/framework/src/Illuminate/Filesystem/FilesystemAdapter.php"
        );
        assert_eq!(loc.range.start.line, 4);

        let local = "<?php\nuse Illuminate\\Support\\Facades\\Storage;\nfunction export($disk, $filename) {\n    $fs = Storage::disk($disk);\n    return $fs->url($filename);\n}";
        let loc = definition(&p, "/project", local, local.find("url").unwrap() + 1)
            .expect("local $fs = Storage::disk(); $fs->url()");
        assert_eq!(
            loc.path,
            "/project/vendor/laravel/framework/src/Illuminate/Filesystem/FilesystemAdapter.php"
        );
        assert_eq!(loc.range.start.line, 4);

        let complete = "<?php\nuse Illuminate\\Support\\Facades\\Storage;\nStorage::disk('oss')->";
        let (m, _) = members_at(&p, complete, complete.len()).expect("Storage::disk() members");
        let names: Vec<&str> = m.methods.iter().map(|(n, _, _)| n.as_str()).collect();
        assert!(names.contains(&"url"), "{names:?}");
        assert!(names.contains(&"temporaryUrl"), "{names:?}");

        let local_complete =
            "<?php\nfunction export($disk) {\n    $fs = Storage::disk($disk);\n    $fs->";
        let (m, _) = members_at(&p, local_complete, local_complete.len()).expect("$fs-> members");
        let names: Vec<&str> = m.methods.iter().map(|(n, _, _)| n.as_str()).collect();
        assert!(names.contains(&"url"), "{names:?}");
    }

    #[test]
    fn resolves_property_types_and_method_return_types() {
        let host = MockHost::install();
        host.add_file(
            "composer.json",
            r#"{"autoload":{"psr-4":{"App\\":"app/"}}}"#,
        );
        host.add_file(
            "app/Services/WorkOrderService.php",
            r#"<?php
namespace App\Services;

use App\Models\WorkOrder;

class WorkOrderService
{
    public function find(int $id): ?WorkOrder { return null; }

    /**
     * @return \Illuminate\Database\Eloquent\Collection<int, WorkOrder>
     */
    public function list() { return collect(); }
}
"#,
        );
        host.add_file(
            "app/Http/Controllers/WorkOrderController.php",
            r#"<?php
namespace App\Http\Controllers;

use App\Models\WorkOrder;
use App\Services\WorkOrderService;

class WorkOrderController
{
    /** @var WorkOrder */
    private $docOrder;

    protected ?WorkOrder $typedOrder = null;

    public function __construct(private readonly WorkOrderService $workOrderService) {}
}
"#,
        );
        let p = project();
        assert_eq!(
            resolve_property_type(
                &p,
                "App\\Http\\Controllers\\WorkOrderController",
                "workOrderService"
            )
            .as_deref(),
            Some("App\\Services\\WorkOrderService")
        );
        assert_eq!(
            resolve_property_type(
                &p,
                "App\\Http\\Controllers\\WorkOrderController",
                "typedOrder"
            )
            .as_deref(),
            Some("App\\Models\\WorkOrder")
        );
        assert_eq!(
            resolve_property_type(
                &p,
                "App\\Http\\Controllers\\WorkOrderController",
                "docOrder"
            )
            .as_deref(),
            Some("App\\Models\\WorkOrder")
        );
        assert_eq!(
            resolve_method_return_type(&p, "App\\Services\\WorkOrderService", "find"),
            Some(("App\\Models\\WorkOrder".into(), false))
        );
        assert_eq!(
            resolve_method_return_type(&p, "App\\Services\\WorkOrderService", "list"),
            Some(("App\\Models\\WorkOrder".into(), true))
        );
    }
}
