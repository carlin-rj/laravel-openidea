use crate::casts;
use crate::eloquent;
use crate::indexer;
use crate::objects;
use crate::php::{Kind, Token, tokenize};
use crate::project::{self, Lines};
use openidea_plugin::{Location, Project};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::ops::ControlFlow;

const MAX_TYPE_HOPS: usize = 12;

fn is_eloquent_base(fqn: &str) -> bool {
    let clean = fqn.trim_start_matches('\\');
    matches!(
        clean,
        "Illuminate\\Database\\Eloquent\\Model"
            | "Illuminate\\Foundation\\Auth\\User"
            | "Illuminate\\Database\\Eloquent\\Relations\\Pivot"
            | "Illuminate\\Database\\Eloquent\\Relations\\MorphPivot"
            | "Eloquent"
    )
}

fn is_eloquent_vendor_short(short: &str) -> bool {
    matches!(
        short,
        "Model" | "Authenticatable" | "Pivot" | "MorphPivot" | "Eloquent"
    )
}

fn walk_hierarchy<F>(
    project: &Project,
    project_map: &[(String, String)],
    include_vendor: bool,
    start_fqn: &str,
    mut visit: F,
) where
    F: FnMut(&str, &str, &str, &ParsedType) -> ControlFlow<()>,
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
        |_clean, rel_path, src, parsed| {
            if let Some((m_start, m_end)) = parsed.method_span(method) {
                let lines = Lines::new(src);
                found = Some(Location {
                    path: project::join(root, rel_path),
                    range: lines.range(src, m_start, m_end),
                });
                return ControlFlow::Break(());
            }
            ControlFlow::Continue(())
        },
    );
    found
}

pub(crate) fn file_for_fqn(project: &Project, root: &str, fqn: &str) -> Option<(String, String)> {
    let clean = fqn.trim_start_matches('\\');
    let project_map = crate::modules::psr4(project, root);
    casts::file_of(project, &project_map, clean)
}

pub(crate) fn is_eloquent_class(project: &Project, root: &str, fqn: &str, src: &str) -> bool {
    let project_map = crate::modules::psr4(project, root);
    let mut queue = VecDeque::new();
    let mut visited = BTreeSet::new();
    queue.push_back((fqn.trim_start_matches('\\').to_owned(), src.to_owned()));
    while let Some((clean, cur_src)) = queue.pop_front() {
        if visited.len() >= 8 || !visited.insert(clean.clone()) {
            continue;
        }
        if is_eloquent_base(&clean) {
            return true;
        }
        let parsed = parse_type(&cur_src);
        let (file_ns, imports) = indexer::imports(&cur_src);
        let ns = if file_ns.is_empty() {
            clean
                .rsplit_once('\\')
                .map(|(n, _)| n.to_owned())
                .unwrap_or_default()
        } else {
            file_ns
        };
        for parent in parsed.parents {
            let parent_fqn = indexer::resolve(&parent, &ns, &imports);
            let clean_parent = parent_fqn.trim_start_matches('\\');
            if is_eloquent_base(clean_parent) {
                return true;
            }
            if let Some((_, p_src)) = casts::file_of(project, &project_map, clean_parent) {
                queue.push_back((clean_parent.to_owned(), p_src));
            } else if is_eloquent_vendor_short(
                clean_parent.rsplit('\\').next().unwrap_or(clean_parent),
            ) {
                return true;
            }
        }
    }
    false
}

pub(crate) fn resolve_project_model(
    project: &Project,
    root: &str,
    caller_text: &str,
    class_name: &str,
) -> Option<(String, String, String)> {
    let fqn = resolve_class_fqn(caller_text, class_name)?;
    let project_map = crate::modules::psr4(project, root);
    let (rel_path, src) = casts::file_of(project, &project_map, &fqn)?;
    is_eloquent_class(project, root, &fqn, &src).then_some((fqn, rel_path, src))
}

fn property_span(text: &str, name: &str) -> Option<(usize, usize)> {
    let tokens = tokenize(text, 0, text.len());
    let mut depth = 0usize;
    let mut i = 0;
    while i < tokens.len() {
        match &tokens[i].kind {
            Kind::Open('{') => depth += 1,
            Kind::Close('}') => depth = depth.saturating_sub(1),
            Kind::Var(v) if depth == 1 && v == name => {
                return Some((tokens[i].start, tokens[i].end));
            }
            Kind::Ident(w) if depth == 1 && w.eq_ignore_ascii_case("function") => {
                if ident(&tokens, i + 1).is_some_and(|n| n.eq_ignore_ascii_case("__construct"))
                    && let Some(open) =
                        (i + 2..tokens.len()).find(|&k| tokens[k].kind == Kind::Open('('))
                {
                    let close = matching_close(&tokens, open);
                    for tok in &tokens[(open + 1).min(close)..close] {
                        if let Kind::Var(v) = &tok.kind
                            && v == name
                        {
                            return Some((tok.start, tok.end));
                        }
                    }
                    i = close;
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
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
                    if let Some(mname) = ident(&tokens, j + 1) {
                        let m_start = tokens[j + 1].start;
                        let m_end = tokens[j + 1].end;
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
                            let b_end = tokens.get(close).map_or(text.len(), |t| t.start);
                            out.push((mname.to_owned(), m_start, m_end, tokens[b].end, b_end));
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
    let project_map = crate::modules::psr4(project, root);
    let root_fqn = fqn.trim_start_matches('\\').to_owned();
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    let mut visit_src = |abs_path: &str, src: &str| {
        let lines = Lines::new(src);
        let mut push = |name: String, detail: String, start: usize, end: usize| {
            let lower = name.to_ascii_lowercase();
            if name.is_empty() || !seen.insert(lower) {
                return;
            }
            out.push(crate::index::Entry::new(
                name,
                Some(detail),
                abs_path,
                lines.range(src, start, end),
            ));
        };
        for (name, ty, off) in eloquent::phpdoc_properties(src) {
            if relation_names.contains(&name.to_ascii_lowercase()) {
                continue;
            }
            let len = name.len();
            push(name, format!("{ty} · @property"), off, off + len);
        }
        for (name, off) in eloquent::fillable_fields(src) {
            let len = name.len();
            push(name, "fillable".to_owned(), off, off + len);
        }
        for (name, expr, off) in eloquent::cast_fields(src) {
            let len = name.len();
            push(name, format!("cast · {expr}"), off, off + len);
        }
        for (name, label, off) in eloquent::attribute_list_fields(src) {
            let len = name.len();
            push(name, label.to_owned(), off, off + len);
        }
        if let Some(members) = objects::read(src) {
            for (name, ty) in members.properties {
                if let Some((start, end)) = property_span(src, &name) {
                    let detail = if ty.is_empty() {
                        "property".to_owned()
                    } else {
                        ty
                    };
                    push(name, detail, start, end);
                }
            }
        }
    };
    let mut saw_root = false;
    walk_hierarchy(
        project,
        &project_map,
        false,
        &root_fqn,
        |clean, rel_path, src, _parsed| {
            if is_eloquent_base(clean) {
                return ControlFlow::Continue(());
            }
            if clean == root_fqn {
                saw_root = true;
            }
            let abs = project::join(root, rel_path);
            visit_src(&abs, src);
            ControlFlow::Continue(())
        },
    );
    if !saw_root && let Some((seed_abs, seed_src)) = seed {
        visit_src(seed_abs, seed_src);
    }
    out
}

pub(crate) fn collect_model_accessors(
    project: &Project,
    root: &str,
    fqn: &str,
    seed: Option<(&str, &str)>,
) -> Vec<crate::index::Entry> {
    let project_map = crate::modules::psr4(project, root);
    let root_fqn = fqn.trim_start_matches('\\').to_owned();
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    let mut visit_src = |abs_path: &str, src: &str| {
        let lines = Lines::new(src);
        for (name, detail, off) in eloquent::model_accessors(src) {
            let lower = name.to_ascii_lowercase();
            if name.is_empty() || !seen.insert(lower) {
                continue;
            }
            let end = src[off..]
                .find(|c: char| !(c.is_alphanumeric() || c == '_'))
                .map_or(src.len(), |i| off + i);
            out.push(crate::index::Entry::new(
                name,
                Some(detail),
                abs_path,
                lines.range(src, off, end),
            ));
        }
    };
    let mut saw_root = false;
    walk_hierarchy(
        project,
        &project_map,
        false,
        &root_fqn,
        |clean, rel_path, src, _parsed| {
            if is_eloquent_base(clean) {
                return ControlFlow::Continue(());
            }
            if clean == root_fqn {
                saw_root = true;
            }
            let abs = project::join(root, rel_path);
            visit_src(&abs, src);
            ControlFlow::Continue(())
        },
    );
    if !saw_root && let Some((seed_abs, seed_src)) = seed {
        visit_src(seed_abs, seed_src);
    }
    out
}

pub(crate) fn collect_model_relations(
    project: &Project,
    root: &str,
    fqn: &str,
    seed: Option<(&str, &str)>,
) -> Vec<(String, String, Option<String>, Location)> {
    let project_map = crate::modules::psr4(project, root);
    let root_fqn = fqn.trim_start_matches('\\').to_owned();
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    let mut visit_src = |clean: &str, abs_path: &str, src: &str| {
        let lines = Lines::new(src);
        let (file_ns, imports) = indexer::imports(src);
        let ns = if file_ns.is_empty() {
            clean
                .rsplit_once('\\')
                .map(|(n, _)| n.to_owned())
                .unwrap_or_default()
        } else {
            file_ns
        };
        for (mname, m_start, m_end, b_start, b_end) in method_bodies(src) {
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
                    path: abs_path.to_owned(),
                    range: lines.range(src, m_start, m_end),
                },
            ));
        }
    };
    let mut saw_root = false;
    walk_hierarchy(
        project,
        &project_map,
        false,
        &root_fqn,
        |clean, rel_path, src, _parsed| {
            if is_eloquent_base(clean) {
                return ControlFlow::Continue(());
            }
            if clean == root_fqn {
                saw_root = true;
            }
            let abs = project::join(root, rel_path);
            visit_src(clean, &abs, src);
            ControlFlow::Continue(())
        },
    );
    if !saw_root && let Some((seed_abs, seed_src)) = seed {
        visit_src(&root_fqn, seed_abs, seed_src);
    }
    out
}

pub(crate) fn find_member_in_fqn(
    project: &Project,
    root: &str,
    fqn: &str,
    member: &str,
    stop_at_eloquent_base: bool,
) -> Option<Location> {
    let project_map = crate::modules::psr4(project, root);
    let mut found = None;
    walk_hierarchy(
        project,
        &project_map,
        !stop_at_eloquent_base,
        fqn,
        |clean, rel_path, src, parsed| {
            if stop_at_eloquent_base && is_eloquent_base(clean) {
                return ControlFlow::Continue(());
            }
            let span = parsed
                .method_span(member)
                .or_else(|| property_span(src, member))
                .or_else(|| {
                    eloquent::phpdoc_properties(src)
                        .into_iter()
                        .find(|(n, _, _)| n == member)
                        .map(|(n, _, off)| (off, off + n.len()))
                })
                .or_else(|| {
                    eloquent::fillable_fields(src)
                        .into_iter()
                        .find(|(n, _)| n == member)
                        .map(|(n, off)| (off, off + n.len()))
                })
                .or_else(|| {
                    eloquent::cast_fields(src)
                        .into_iter()
                        .find(|(n, _, _)| n == member)
                        .map(|(n, _, off)| (off, off + n.len()))
                })
                .or_else(|| {
                    eloquent::model_accessors(src)
                        .into_iter()
                        .find(|(n, _, _)| n == member)
                        .map(|(_, _, off)| {
                            let end = src[off..]
                                .find(|c: char| !(c.is_alphanumeric() || c == '_'))
                                .map_or(src.len(), |i| off + i);
                            (off, end)
                        })
                });
            if let Some((m_start, m_end)) = span {
                let lines = Lines::new(src);
                found = Some(Location {
                    path: project::join(root, rel_path),
                    range: lines.range(src, m_start, m_end),
                });
                return ControlFlow::Break(());
            }
            ControlFlow::Continue(())
        },
    );
    found
}

pub(crate) fn resolve_property_type_seeded(
    project: &Project,
    root: &str,
    fqn: &str,
    prop_name: &str,
    seed_src: Option<&str>,
) -> Option<String> {
    let project_map = crate::modules::psr4(project, root);
    let root_fqn = fqn.trim_start_matches('\\').to_owned();
    let mut found = None;
    let mut saw_root = false;
    walk_hierarchy(
        project,
        &project_map,
        false,
        &root_fqn,
        |clean, _rel_path, src, _parsed| {
            if is_eloquent_base(clean) {
                return ControlFlow::Continue(());
            }
            if clean == root_fqn {
                saw_root = true;
            }
            if let Some(raw_ty) = property_type_in_source(src, prop_name) {
                let (file_ns, imports) = indexer::imports(src);
                let ns = if file_ns.is_empty() {
                    clean
                        .rsplit_once('\\')
                        .map(|(n, _)| n.to_owned())
                        .unwrap_or_default()
                } else {
                    file_ns
                };
                found = Some(resolve_type_name(&raw_ty, clean, &ns, &imports));
                return ControlFlow::Break(());
            }
            ControlFlow::Continue(())
        },
    );
    if found.is_none()
        && !saw_root
        && let Some(src) = seed_src
        && let Some(raw_ty) = property_type_in_source(src, prop_name)
    {
        let (file_ns, imports) = indexer::imports(src);
        let ns = if file_ns.is_empty() {
            root_fqn
                .rsplit_once('\\')
                .map(|(n, _)| n.to_owned())
                .unwrap_or_default()
        } else {
            file_ns
        };
        found = Some(resolve_type_name(&raw_ty, &root_fqn, &ns, &imports));
    }
    found
}

pub(crate) fn resolve_method_return_type(
    project: &Project,
    root: &str,
    fqn: &str,
    method_name: &str,
) -> Option<(String, bool)> {
    let project_map = crate::modules::psr4(project, root);
    let mut found = None;
    walk_hierarchy(
        project,
        &project_map,
        false,
        fqn,
        |clean, _rel_path, src, _parsed| {
            if is_eloquent_base(clean) {
                return ControlFlow::Continue(());
            }
            if let Some((raw_ty, many)) = method_return_type_in_source(src, method_name) {
                let (file_ns, imports) = indexer::imports(src);
                let ns = if file_ns.is_empty() {
                    clean
                        .rsplit_once('\\')
                        .map(|(n, _)| n.to_owned())
                        .unwrap_or_default()
                } else {
                    file_ns
                };
                found = Some((resolve_type_name(&raw_ty, clean, &ns, &imports), many));
                return ControlFlow::Break(());
            }
            ControlFlow::Continue(())
        },
    );
    found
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
                let inner = clean[lt + 1..gt].trim();
                let arg = inner.rsplit(',').next().unwrap_or(inner).trim();
                if let Some((cls, _)) = pick_class_type(arg) {
                    return Some((cls, true));
                }
            }
            if let Some((cls, many)) = pick_class_type(&clean[..lt]) {
                return Some((cls, many));
            }
        }
        let lower = clean.to_ascii_lowercase();
        if matches!(
            lower.as_str(),
            "null"
                | "void"
                | "never"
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
                | "false"
                | "true"
                | "callable"
                | "iterable"
        ) {
            continue;
        }
        let short = clean.rsplit('\\').next().unwrap_or(clean);
        if matches!(
            short.to_ascii_lowercase().as_str(),
            "builder" | "relation" | "hasmany" | "hasone" | "belongsto" | "belongstomany"
        ) {
            continue;
        }
        if short.chars().next().is_some_and(|c| c.is_ascii_uppercase())
            || matches!(lower.as_str(), "self" | "static" | "$this")
        {
            return Some((clean.to_owned(), false));
        }
    }
    None
}

fn docblock_tag_value(text: &str, before_byte: usize, tag: &str) -> Option<String> {
    let prefix = text[..before_byte].trim_end();
    let rest = prefix.strip_suffix("*/")?;
    let open = rest.rfind("/**")?;
    let block = &rest[open + 3..];
    for line in block.lines().rev() {
        let trimmed = line.trim().trim_start_matches('*').trim();
        if let Some(val) = trimmed.strip_prefix(tag) {
            return Some(val.trim().to_owned());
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
                if ident(&tokens, i + 1).is_some_and(|n| n.eq_ignore_ascii_case("__construct"))
                    && let Some(open) =
                        (i + 2..tokens.len()).find(|&k| tokens[k].kind == Kind::Open('('))
                {
                    let close = matching_close(&tokens, open);
                    let mut p = open + 1;
                    while p < close {
                        if matches!(&tokens[p].kind, Kind::Var(v) if v == prop_name) {
                            let mut start = p;
                            while start > open + 1 && tokens[start - 1].kind != Kind::Comma {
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
                        if let Some(doc_ret) = docblock_tag_value(text, tokens[i].start, "@return ")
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
                        if let Some(doc_ret) = docblock_tag_value(text, tokens[i].start, "@return ")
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
            found = None;
            let mut j = i + 2;
            while j < tokens.len() && tokens[j].kind != Kind::Semicolon {
                if tokens[j].kind == Kind::Open('(') {
                    let close = matching_close(tokens, j);
                    if close < tokens.len()
                        && tokens
                            .get(close + 1)
                            .is_some_and(|t| t.kind == Kind::Semicolon)
                    {
                        if let Some(cls) = container_call_class(tokens, j, close) {
                            found = Some(cls);
                        }
                        break;
                    }
                }
                j += 1;
            }
        }
        i += 1;
    }
    found
}

pub(crate) fn resolve_class_fqn(text: &str, raw_class: &str) -> Option<String> {
    let (ns, imports) = indexer::imports(text);
    if raw_class.eq_ignore_ascii_case("self") || raw_class.eq_ignore_ascii_case("static") {
        let own = crate::scope_of(text).class?;
        return Some(indexer::resolve(&own, &ns, &imports));
    }
    Some(indexer::resolve(raw_class, &ns, &imports))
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

#[derive(Default)]
struct ParsedType {
    parents: Vec<String>,
    traits: Vec<String>,
    methods: Vec<(String, usize, usize)>,
}

impl ParsedType {
    fn method_span(&self, name: &str) -> Option<(usize, usize)> {
        self.methods
            .iter()
            .find(|(m, _, _)| m.eq_ignore_ascii_case(name))
            .map(|(_, s, e)| (*s, *e))
    }
}

fn parse_type(text: &str) -> ParsedType {
    let tokens = tokenize(text, 0, text.len());
    let Some(at) = (0..tokens.len()).find(|&i| {
        ident(&tokens, i).is_some_and(|s| {
            s.eq_ignore_ascii_case("class")
                || s.eq_ignore_ascii_case("interface")
                || s.eq_ignore_ascii_case("trait")
        }) && !matches!(
            i.checked_sub(1).map(|k| &tokens[k].kind),
            Some(Kind::DoubleColon)
        ) && ident(&tokens, i + 1).is_some()
    }) else {
        return ParsedType::default();
    };
    let mut out = ParsedType::default();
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
        return out;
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
                while j < body_end && !matches!(tokens[j].kind, Kind::Semicolon | Kind::Open('{')) {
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
                if let Some(name) = ident(&tokens, j + 1) {
                    out.methods
                        .push((name.to_owned(), tokens[j + 1].start, tokens[j + 1].end));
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
    out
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
}
