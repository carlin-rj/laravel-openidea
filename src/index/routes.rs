use super::Entry;
use crate::indexer;
use crate::php::{CallKind, Kind, Token, callee_before, tokenize};
use crate::project::Lines;
use openidea_plugin::{Location, Project};
use std::collections::BTreeMap;

const VERBS: [&str; 9] = [
    "get", "post", "put", "patch", "delete", "options", "any", "match", "view",
];
const RESOURCE: [&str; 7] = [
    "index", "create", "store", "show", "edit", "update", "destroy",
];
const API_RESOURCE: [&str; 5] = ["index", "store", "show", "update", "destroy"];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Route {
    pub name: Option<String>,
    pub detail: Option<String>,
    pub start: usize,
    pub end: usize,
    pub uri: Option<(usize, usize)>,
    pub action: Option<(String, String)>,
    pub action_span: Option<(usize, usize)>,
    pub class_fqn: Option<String>,
}

pub fn index_all(project: &Project, root: &str) -> (Vec<Entry>, Vec<Entry>) {
    let mut named = Vec::new();
    let mut action_entries = Vec::new();
    let route_files = crate::routefiles::RouteFiles::load(project, root);
    for path in route_files.paths(project, root) {
        let Ok(text) = crate::project::read_listed(project, &path) else {
            continue;
        };
        let lines = Lines::new(&text);
        let source = route_files.source(&crate::project::rel(root, &path).replace('\\', "/"));
        for r in parse_in(&text, &source) {
            if let Some(name) = &r.name {
                named.push(Entry {
                    key: name.clone(),
                    detail: r.detail.clone(),
                    location: Location {
                        path: path.clone(),
                        range: lines.range(&text, r.start, r.end),
                    },
                });
            }
            if let Some((class, method)) = r.action {
                let detail = match (&r.name, &r.detail) {
                    (Some(n), Some(d)) => format!("{d} · {n}"),
                    (None, Some(d)) => d.clone(),
                    (Some(n), None) => n.clone(),
                    (None, None) => String::new(),
                };
                action_entries.push(Entry::new(
                    format!("{class}@{method}"),
                    Some(detail),
                    &path,
                    lines.range(&text, r.start, r.end),
                ));
            }
        }
    }
    named.extend(super::folio::named_routes(project, root));
    if let Ok(text) = project.read_file(CACHE) {
        let known: std::collections::BTreeSet<String> =
            named.iter().map(|e| e.key.clone()).collect();
        let lines = Lines::new(&text);
        let path = crate::project::join(root, CACHE);
        named.extend(
            cached(&text)
                .into_iter()
                .filter(|r| !known.contains(&r.name))
                .map(|r| Entry {
                    key: r.name,
                    detail: Some(format!("{} {}", r.method, r.uri)),
                    location: Location {
                        path: path.clone(),
                        range: lines.range(&text, r.at, r.at),
                    },
                }),
        );
    }
    named.sort_by(|a, b| a.key.cmp(&b.key));
    (named, action_entries)
}

pub const CACHE: &str = "bootstrap/cache/routes-v7.php";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cached {
    pub name: String,
    pub method: String,
    pub uri: String,
    pub action: Option<String>,
    pub at: usize,
}

fn exported(chunk: &str, key: &str) -> Option<(String, usize)> {
    let marker = format!("'{key}' => '");
    let start = chunk.find(&marker)? + marker.len();
    let mut out = String::new();
    let mut chars = chunk[start..].chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => out.extend(chars.next()),
            '\'' => return Some((out, start)),
            c => out.push(c),
        }
    }
    None
}

pub fn cached(text: &str) -> Vec<Cached> {
    let Some(attributes) = text.find("'attributes' =>") else {
        return Vec::new();
    };
    let marker = "'methods' =>";
    let mut starts: Vec<usize> = text[attributes..]
        .match_indices(marker)
        .map(|(i, _)| attributes + i)
        .collect();
    starts.push(text.len());
    let mut out = Vec::new();
    for pair in starts.windows(2) {
        let chunk = &text[pair[0]..pair[1]];
        let Some((uri, at)) = exported(chunk, "uri") else {
            continue;
        };
        let Some((name, _)) = exported(chunk, "as") else {
            continue;
        };
        if name.starts_with("generated::") {
            continue;
        }
        let methods_end = chunk.find(')').unwrap_or(chunk.len());
        let method = chunk[marker.len().min(methods_end)..methods_end]
            .split('\'')
            .skip(1)
            .step_by(2)
            .find(|m| *m != "HEAD")
            .unwrap_or("GET")
            .to_owned();
        let uri = if uri.starts_with('/') {
            uri
        } else {
            format!("/{uri}")
        };
        out.push(Cached {
            name,
            method,
            uri,
            action: exported(chunk, "uses")
                .map(|(a, _)| a)
                .filter(|a| !a.starts_with("O:")),
            at: pair[0] + at,
        });
    }
    out
}

#[derive(Default)]
struct Chain {
    name: Option<(String, usize, usize)>,
    verb: Option<String>,
    uri: Option<(String, usize, usize)>,
    resource: Option<(bool, String, usize, usize)>,
    only: Vec<String>,
    except: Vec<String>,
    class: Option<String>,
    class_fqn: Option<String>,
    method: Option<String>,
    action_span: Option<(usize, usize)>,
    prefix: Option<String>,
    namespace: Option<String>,
    controller: Option<(String, Option<String>)>,
}

struct Frame {
    method: Option<String>,
    arg: usize,
    bracket: char,
    group: Option<String>,
    uri: Option<String>,
    namespace: Option<String>,
    controller: Option<(String, Option<String>)>,
}

fn str_at(tokens: &[Token], i: usize) -> Option<&str> {
    match tokens.get(i).map(|t| &t.kind) {
        Some(Kind::Str { value, .. }) => Some(value),
        _ => None,
    }
}

fn join_namespace(base: &str, add: &str) -> String {
    let trimmed = add.trim();
    if let Some(abs) = trimmed.strip_prefix('\\') {
        return format!("\\{}", abs.trim_end_matches('\\'));
    }
    let add = trimmed.trim_end_matches('\\');
    let vendor = |ns: &str| ns.split_once('\\').map(|(first, _)| first.to_owned());
    if base.is_empty() || vendor(add).is_some_and(|first| vendor(base) == Some(first)) {
        add.to_owned()
    } else if add.is_empty() {
        base.to_owned()
    } else {
        format!("{base}\\{add}")
    }
}

pub const APP_CONTROLLERS: &str = "App\\Http\\Controllers";

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Source {
    pub namespace: String,
    pub name: String,
    pub uri: String,
    pub dotted_names: bool,
}

impl Source {
    pub fn enter(&mut self, attribute: &str, value: &str) {
        match attribute {
            "namespace" => {
                self.namespace = join_namespace(&self.namespace, value)
                    .trim_start_matches('\\')
                    .to_owned();
            }
            "prefix" => self.uri = join_uri(&self.uri, value),
            "as" if self.name.is_empty() => self.name = value.to_owned(),
            "as" => self.name = format!("{}.{value}", self.name),
            _ => {}
        }
    }
}

fn resolve_string_fqn(raw: &str, active_ns: &str) -> (String, String) {
    let trimmed = raw.trim();
    let fqn = if let Some(abs) = trimmed.strip_prefix('\\') {
        abs.trim_end_matches('\\').to_owned()
    } else {
        let combined = join_namespace(active_ns, trimmed);
        if let Some(abs) = combined.strip_prefix('\\') {
            abs.to_owned()
        } else {
            combined
        }
    };
    let short = fqn.rsplit('\\').next().unwrap_or(&fqn).to_owned();
    (short, fqn)
}

fn resolve_class_token(
    raw: &str,
    file_ns: &str,
    imports: &BTreeMap<String, String>,
) -> (String, Option<String>) {
    let trimmed = raw.trim();
    let fqn = if trimmed.starts_with('\\') || trimmed.contains('\\') || !file_ns.is_empty() {
        Some(indexer::resolve(trimmed, file_ns, imports))
    } else {
        imports.get(trimmed).cloned()
    };
    let short = trimmed.rsplit('\\').next().unwrap_or(trimmed).to_owned();
    (short, fqn)
}

fn apply_string_action(
    chain: &mut Chain,
    value: &str,
    start: usize,
    end: usize,
    active_ns: &str,
    active_ctrl: Option<&(String, Option<String>)>,
    resource_only: bool,
) {
    let value = value.trim();
    if value.is_empty() {
        return;
    }
    if !resource_only {
        if let Some((raw_cls, raw_method)) = value.split_once('@') {
            let raw_cls = raw_cls.trim();
            let raw_method = raw_method.trim();
            if raw_cls.is_empty() || raw_method.is_empty() {
                return;
            }
            let (short, fqn) = resolve_string_fqn(raw_cls, active_ns);
            chain.class = Some(short);
            chain.class_fqn = Some(fqn);
            chain.method = Some(raw_method.to_owned());
            chain.action_span = Some((start, end));
            return;
        }
        if let Some((ctrl_short, ctrl_fqn)) = active_ctrl
            && !value.contains('\\')
        {
            chain.class = Some(ctrl_short.clone());
            chain.class_fqn = ctrl_fqn.clone();
            chain.method = Some(value.to_owned());
            chain.action_span = Some((start, end));
            return;
        }
    }
    let (short, fqn) = resolve_string_fqn(value, active_ns);
    chain.class = Some(short);
    chain.class_fqn = Some(fqn);
    chain.action_span = Some((start, end));
}

fn join_uri(prefix: &str, uri: &str) -> String {
    let joined = format!(
        "{}/{}",
        prefix.trim_end_matches('/'),
        uri.trim_start_matches('/')
    );
    let joined = joined.trim_end_matches('/');
    if joined.is_empty() {
        "/".into()
    } else if joined.starts_with('/') {
        joined.to_owned()
    } else {
        format!("/{joined}")
    }
}

fn emit(done: Chain, prefix: &str, uri_prefix: &str, out: &mut Vec<Route>) {
    if let Some((api, name, start, end)) = done.resource {
        let actions = if api {
            &API_RESOURCE[..]
        } else {
            &RESOURCE[..]
        };
        for action in actions {
            let wanted = (done.only.is_empty() || done.only.iter().any(|o| o == action))
                && !done.except.iter().any(|x| x == action);
            if wanted {
                out.push(Route {
                    name: Some(format!("{prefix}{name}.{action}")),
                    detail: Some(format!("resource {}", join_uri(uri_prefix, &name))),
                    start,
                    end,
                    uri: None,
                    action: done.class.clone().map(|c| (c, (*action).to_owned())),
                    action_span: done.action_span,
                    class_fqn: done.class_fqn.clone(),
                });
            }
        }
    } else {
        let detail = match (&done.verb, &done.uri) {
            (Some(v), Some((u, ..))) => Some(format!(
                "{} {}",
                v.to_ascii_uppercase(),
                join_uri(uri_prefix, u)
            )),
            (Some(v), None) => Some(v.to_ascii_uppercase()),
            _ => None,
        };
        let action = done.verb.as_ref().and_then(|_| {
            let class = done.class.clone()?;
            Some((
                class,
                done.method.clone().unwrap_or_else(|| "__invoke".into()),
            ))
        });
        let (name, start, end) = match (done.name, &done.uri) {
            (Some((n, s, e)), _) => (Some(format!("{prefix}{n}")), s, e),
            (None, Some((_, s, e))) if action.is_some() => (None, *s, *e),
            (None, None) if action.is_some() => match done.action_span {
                Some((s, e)) => (None, s, e),
                None => return,
            },
            _ => return,
        };
        let uri = done.uri.as_ref().map(|(_, s, e)| (*s, *e));
        out.push(Route {
            name,
            detail,
            start,
            end,
            uri,
            action,
            action_span: done.action_span,
            class_fqn: done.class_fqn,
        });
    }
}

#[cfg(test)]
pub fn parse(text: &str) -> Vec<Route> {
    parse_in(
        text,
        &Source {
            namespace: APP_CONTROLLERS.to_owned(),
            ..Source::default()
        },
    )
}

fn routes_call(tokens: &[Token], action: usize) -> bool {
    let mut depth = 0usize;
    let mut i = action;
    let open = loop {
        let Some(k) = i.checked_sub(1) else {
            return false;
        };
        i = k;
        match tokens[i].kind {
            Kind::Close(_) => depth += 1,
            Kind::Open('(') if depth == 0 => break i,
            Kind::Open(_) => depth = depth.saturating_sub(1),
            _ => {}
        }
    };
    let mut at = open;
    while let Some(op) = at.checked_sub(2) {
        if !matches!(tokens[op].kind, Kind::ObjectOp | Kind::DoubleColon) {
            return false;
        }
        let Some(before) = op.checked_sub(1) else {
            return false;
        };
        match &tokens[before].kind {
            Kind::Ident(name) | Kind::Var(name) => {
                let name = name.rsplit('\\').next().unwrap_or(name);
                return ["route", "router", "app", "api"]
                    .iter()
                    .any(|known| name.eq_ignore_ascii_case(known));
            }
            Kind::Close(')') => {
                let mut depth = 0usize;
                let mut k = before;
                loop {
                    match tokens[k].kind {
                        Kind::Close(_) => depth += 1,
                        Kind::Open(_) => depth -= 1,
                        _ => {}
                    }
                    if depth == 0 {
                        break;
                    }
                    let Some(previous) = k.checked_sub(1) else {
                        return false;
                    };
                    k = previous;
                }
                at = k;
            }
            _ => return false,
        }
    }
    false
}

pub fn parse_in(text: &str, source: &Source) -> Vec<Route> {
    let root_ns = source.namespace.trim_end_matches('\\');
    let (file_ns, imports) = indexer::imports(text);
    let tokens = tokenize(text, 0, text.len());
    let mut frames: Vec<Frame> = Vec::new();
    let mut chains: Vec<Chain> = vec![Chain::default()];
    let mut out = Vec::new();
    let prefix = |frames: &[Frame]| {
        let joint = if source.dotted_names { "." } else { "" };
        std::iter::once(source.name.as_str())
            .chain(frames.iter().filter_map(|f| f.group.as_deref()))
            .filter(|name| !name.is_empty())
            .fold(String::new(), |acc, name| acc + name + joint)
    };
    let uri_prefix = |frames: &[Frame]| {
        frames
            .iter()
            .filter_map(|f| f.uri.as_deref())
            .fold(source.uri.clone(), |acc, p| join_uri(&acc, p))
    };
    let namespace_prefix = |frames: &[Frame], extra: Option<&str>| {
        let ns = frames
            .iter()
            .filter_map(|f| f.namespace.as_deref())
            .fold(root_ns.to_owned(), |acc, p| join_namespace(&acc, p));
        match extra {
            Some(add) => join_namespace(&ns, add),
            None => ns,
        }
    };
    let active_controller = |frames: &[Frame], extra: Option<&(String, Option<String>)>| {
        extra.cloned().or_else(|| {
            frames
                .iter()
                .rev()
                .find_map(|f| f.controller.as_ref())
                .cloned()
        })
    };
    for (i, t) in tokens.iter().enumerate() {
        let chain = chains.last_mut().expect("root chain");
        match &t.kind {
            Kind::Open('{') => {
                frames.push(Frame {
                    method: None,
                    arg: 0,
                    bracket: '{',
                    group: None,
                    uri: None,
                    namespace: None,
                    controller: None,
                });
                chains.push(Chain::default());
            }
            Kind::Close('}') => {
                frames.pop();
                if chains.len() > 1 {
                    chains.pop();
                }
            }
            Kind::Open(c) => {
                let method = if *c == '(' {
                    callee_before(&tokens, i)
                        .filter(|c| c.kind != CallKind::Function)
                        .map(|c| c.name)
                } else {
                    None
                };
                let is_group = method.as_deref() == Some("group");
                let group =
                    is_group.then(|| chain.name.take().map(|(n, ..)| n).unwrap_or_default());
                let uri = if is_group { chain.prefix.take() } else { None };
                let namespace = if is_group {
                    chain.namespace.take()
                } else {
                    None
                };
                let controller = if is_group {
                    chain.controller.take()
                } else {
                    None
                };
                frames.push(Frame {
                    method,
                    arg: 0,
                    bracket: *c,
                    group,
                    uri,
                    namespace,
                    controller,
                });
            }
            Kind::Close(_) => {
                if frames.last().is_some_and(|f| f.group.is_some()) {
                    emit(
                        std::mem::take(chain),
                        &prefix(&frames),
                        &uri_prefix(&frames),
                        &mut out,
                    );
                }
                frames.pop();
            }
            Kind::Comma => {
                if let Some(f) = frames.last_mut() {
                    f.arg += 1;
                }
            }
            Kind::Semicolon => emit(
                std::mem::take(chain),
                &prefix(&frames),
                &uri_prefix(&frames),
                &mut out,
            ),
            Kind::Ident(class)
                if class == "class"
                    && i >= 2
                    && tokens[i - 1].kind == Kind::DoubleColon
                    && let Kind::Ident(name) = &tokens[i - 2].kind =>
            {
                let n = frames.len();
                let frame = match n {
                    0 => None,
                    _ if frames[n - 1].bracket == '(' => Some(&frames[n - 1]),
                    _ if n >= 2 && frames[n - 1].bracket == '[' => Some(&frames[n - 2]),
                    _ => None,
                };
                let controller_group =
                    frame.is_some_and(|f| f.arg == 0 && f.method.as_deref() == Some("controller"));
                let fallback_route =
                    frame.is_some_and(|f| f.arg == 0 && f.method.as_deref() == Some("fallback"));
                let routed = frame.is_some_and(|f| {
                    (f.arg == 1
                        && f.method.as_deref().is_some_and(|m| {
                            VERBS.contains(&m) || m == "resource" || m == "apiresource"
                        }))
                        || (f.arg == 2 && f.method.as_deref() == Some("match"))
                        || fallback_route
                });
                if controller_group {
                    let (short, fqn) = resolve_class_token(name, &file_ns, &imports);
                    chain.controller = Some((short, fqn));
                } else if routed {
                    if fallback_route && chain.verb.is_none() {
                        chain.verb = Some("fallback".to_owned());
                    }
                    let (short, fqn) = resolve_class_token(name, &file_ns, &imports);
                    let cls_start = tokens[i - 2].end.saturating_sub(short.len());
                    chain.class = Some(short);
                    chain.class_fqn = fqn;
                    chain.action_span = Some((cls_start, tokens[i - 2].end));
                }
            }
            Kind::Str { value, .. } => {
                if i > 0 && tokens[i - 1].kind == Kind::DoubleArrow {
                    continue;
                }
                if str_at(&tokens, i).is_some()
                    && tokens
                        .get(i + 1)
                        .is_some_and(|n| n.kind == Kind::DoubleArrow)
                {
                    if let Some(v) = str_at(&tokens, i + 2) {
                        let n = frames.len();
                        let in_group =
                            n >= 2 && frames[n - 1].bracket == '[' && frames[n - 2].group.is_some();
                        match value.as_str() {
                            "as" if in_group => {
                                frames[n - 2].group.get_or_insert_default().push_str(v);
                            }
                            "prefix" if in_group => {
                                frames[n - 2].uri = Some(v.to_owned());
                            }
                            "namespace" if in_group => {
                                let updated = match frames[n - 2].namespace.as_deref() {
                                    Some(prev) => join_namespace(prev, v),
                                    None => join_namespace("", v),
                                };
                                frames[n - 2].namespace = Some(updated);
                            }
                            "as" => {
                                chain.name =
                                    Some((v.to_owned(), tokens[i + 2].start, tokens[i + 2].end));
                            }
                            "namespace" => {
                                let updated = match chain.namespace.as_deref() {
                                    Some(prev) => join_namespace(prev, v),
                                    None => join_namespace("", v),
                                };
                                chain.namespace = Some(updated);
                            }
                            "uses"
                                if n >= 2
                                    && frames[n - 1].bracket == '['
                                    && frames[n - 2]
                                        .method
                                        .as_deref()
                                        .is_some_and(|m| VERBS.contains(&m) || m == "fallback") =>
                            {
                                let active_ns =
                                    namespace_prefix(&frames, chain.namespace.as_deref());
                                let active_ctrl =
                                    active_controller(&frames, chain.controller.as_ref());
                                apply_string_action(
                                    chain,
                                    v,
                                    tokens[i + 2].start,
                                    tokens[i + 2].end,
                                    &active_ns,
                                    active_ctrl.as_ref(),
                                    false,
                                );
                            }
                            _ => {}
                        }
                    }
                    continue;
                }
                let n = frames.len();
                let (frame, in_array) = match n {
                    0 => continue,
                    _ if frames[n - 1].bracket == '(' => (&frames[n - 1], false),
                    _ if n >= 2 && frames[n - 1].bracket == '[' && frames[n - 2].bracket == '(' => {
                        (&frames[n - 2], true)
                    }
                    _ => continue,
                };
                let Some(method) = frame.method.as_deref() else {
                    continue;
                };
                let active_ns = namespace_prefix(&frames, chain.namespace.as_deref());
                let active_ctrl = active_controller(&frames, chain.controller.as_ref());
                match (method, frame.arg, in_array) {
                    ("name", 0, false) => {
                        if frames.len() == 1
                            || frames[..n - 1]
                                .iter()
                                .all(|f| f.bracket != '(' || f.group.is_some())
                        {
                            chain.name = Some((value.clone(), t.start, t.end));
                        }
                    }
                    ("resource", 0, false) => {
                        chain.resource = Some((false, value.clone(), t.start, t.end))
                    }
                    ("apiresource", 0, false) => {
                        chain.resource = Some((true, value.clone(), t.start, t.end))
                    }
                    ("resource" | "apiresource", 1, false) => {
                        apply_string_action(chain, value, t.start, t.end, &active_ns, None, true)
                    }
                    ("namespace", 0, false) => {
                        let updated = match chain.namespace.as_deref() {
                            Some(prev) => join_namespace(prev, value),
                            None => join_namespace("", value),
                        };
                        chain.namespace = Some(updated);
                    }
                    ("only", _, _) => chain.only.push(value.clone()),
                    ("except", _, _) => chain.except.push(value.clone()),
                    ("match", 1, false) => chain.uri = Some((value.clone(), t.start, t.end)),
                    ("match", 2, false) if routes_call(&tokens, i) => apply_string_action(
                        chain,
                        value,
                        t.start,
                        t.end,
                        &active_ns,
                        active_ctrl.as_ref(),
                        false,
                    ),
                    ("fallback", 0, false) if routes_call(&tokens, i) => {
                        if chain.verb.is_none() {
                            chain.verb = Some("fallback".to_owned());
                        }
                        apply_string_action(
                            chain,
                            value,
                            t.start,
                            t.end,
                            &active_ns,
                            active_ctrl.as_ref(),
                            false,
                        );
                    }
                    ("prefix", 0, false) => chain.prefix = Some(value.clone()),
                    (verb, 1, true) | (verb, 2, true)
                        if (verb == "match" && frame.arg == 2
                            || verb != "match" && frame.arg == 1 && VERBS.contains(&verb))
                            && chain.class.is_some() =>
                    {
                        chain.method = Some(value.clone());
                        chain.action_span = Some((t.start, t.end));
                    }
                    ("match", 0, true) => {
                        let verb = chain
                            .verb
                            .take()
                            .map_or(value.clone(), |v| format!("{v}|{value}"));
                        chain.verb = Some(verb);
                    }
                    (verb, 0, false) if VERBS.contains(&verb) && verb != "match" => {
                        chain.verb = Some(verb.to_owned());
                        chain.uri = Some((value.clone(), t.start, t.end));
                    }
                    (verb, 1, false)
                        if VERBS.contains(&verb)
                            && !matches!(verb, "match" | "view")
                            && routes_call(&tokens, i) =>
                    {
                        apply_string_action(
                            chain,
                            value,
                            t.start,
                            t.end,
                            &active_ns,
                            active_ctrl.as_ref(),
                            false,
                        );
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(text: &str) -> Vec<(String, Option<String>)> {
        parse(text)
            .into_iter()
            .filter_map(|r| Some((r.name?, r.detail)))
            .collect()
    }

    #[test]
    fn names_routes_with_group_prefixes() {
        let text = r#"<?php
use Illuminate\Support\Facades\Route;

Route::get('/', function () {
    return view('welcome');
})->name('home');

Route::middleware('auth')->name('admin.')->prefix('admin')->group(function () {
    Route::post('/users', [UserController::class, 'store'])->name('users.store');
    Route::name('reports.')->group(function () {
        Route::get('/daily', DailyController::class)->name('daily');
    });
});

Route::group(['as' => 'api.', 'prefix' => 'api'], function () {
    Route::match(['get', 'post'], '/ping', PingController::class)->name('ping');
});

Route::view('/about', 'about')->name('about');
"#;
        assert_eq!(
            names(text),
            [
                ("home".into(), Some("GET /".into())),
                ("admin.users.store".into(), Some("POST /admin/users".into())),
                (
                    "admin.reports.daily".into(),
                    Some("GET /admin/daily".into())
                ),
                ("api.ping".into(), Some("GET|POST /api/ping".into())),
                ("about".into(), Some("VIEW /about".into())),
            ]
        );
    }

    #[test]
    fn records_controller_actions() {
        let text = "<?php\nRoute::prefix('v1')->group(function () {\n    Route::get('/users', [UserController::class, 'index']);\n    Route::post('/ping', PingController::class)->name('ping');\n});\nRoute::resource('photos', PhotoController::class)->only(['show']);\n";
        let got: Vec<_> = parse(text)
            .into_iter()
            .map(|r| (r.action, r.name, r.detail))
            .collect();
        assert_eq!(
            got,
            [
                (
                    Some(("UserController".into(), "index".into())),
                    None,
                    Some("GET /v1/users".into())
                ),
                (
                    Some(("PingController".into(), "__invoke".into())),
                    Some("ping".into()),
                    Some("POST /v1/ping".into())
                ),
                (
                    Some(("PhotoController".into(), "show".into())),
                    Some("photos.show".into()),
                    Some("resource /photos".into())
                ),
            ]
        );
    }

    #[test]
    fn reads_named_routes_from_the_route_cache() {
        let text = "<?php\n\napp('router')->setCompiledRoutes(\n    array (\n  'compiled' => \n  array (\n    'static' => array ( ),\n  ),\n  'attributes' => \n  array (\n    'sanctum.csrf-cookie' => \n    array (\n      'methods' => \n      array (\n        0 => 'GET',\n        1 => 'HEAD',\n      ),\n      'uri' => 'sanctum/csrf-cookie',\n      'action' => \n      array (\n        'uses' => 'Laravel\\\\Sanctum\\\\Http\\\\Controllers\\\\CsrfCookieController@show',\n        'as' => 'sanctum.csrf-cookie',\n      ),\n    ),\n    'generated::a1' => \n    array (\n      'methods' => \n      array (\n        0 => 'POST',\n      ),\n      'uri' => 'webhook',\n      'action' => \n      array (\n        'as' => 'generated::a1',\n      ),\n    ),\n    'horizon.index' => \n    array (\n      'methods' => \n      array (\n        0 => 'GET',\n        1 => 'HEAD',\n      ),\n      'uri' => 'horizon/{view?}',\n      'action' => \n      array (\n        'as' => 'horizon.index',\n      ),\n    ),\n  ),\n));\n";
        let routes = cached(text);
        assert_eq!(
            routes
                .iter()
                .map(|r| (r.name.as_str(), r.method.as_str(), r.uri.as_str()))
                .collect::<Vec<_>>(),
            [
                ("sanctum.csrf-cookie", "GET", "/sanctum/csrf-cookie"),
                ("horizon.index", "GET", "/horizon/{view?}"),
            ]
        );
        assert_eq!(
            routes[0].action.as_deref(),
            Some("Laravel\\Sanctum\\Http\\Controllers\\CsrfCookieController@show")
        );
        assert_eq!(&text[routes[0].at..routes[0].at + 7], "sanctum");
    }

    #[test]
    fn expands_resources() {
        let text = "<?php\nRoute::resource('photos', PhotoController::class)->only(['index', 'show']);\nRoute::name('v1.')->group(fn () => Route::apiResource('posts', PostController::class)->except('destroy'));\n";
        let got: Vec<_> = names(text).into_iter().map(|(n, _)| n).collect();
        assert_eq!(
            got,
            [
                "photos.index",
                "photos.show",
                "v1.posts.index",
                "v1.posts.store",
                "v1.posts.show",
                "v1.posts.update"
            ]
        );
    }

    #[test]
    fn parses_string_actions_and_namespace_groups() {
        let text = r#"<?php
use App\Http\Controllers\OrderController;

Route::post('/users', 'UserController@store')->name('users.store');
Route::middleware('auth')->get('/profile', '\App\Http\Controllers\Api\ProfileController@show');
Route::match(['get', 'post'], '/search', 'SearchController@query');
Route::get('/uses', ['uses' => 'UsesController@handle', 'as' => 'uses.handle']);
Route::fallback('FallbackController@handle');

Route::namespace('Admin')->group(function () {
    Route::namespace('V1')->group(function () {
        Route::post('/orders', 'Sub\OrderController@create');
    });
});

Route::group(['namespace' => 'Billing'], function () {
    Route::resource('invoices', 'InvoiceController')->only(['index']);
});

Route::controller(OrderController::class)->group(function () {
    Route::get('/orders', 'index');
});
"#;
        let parsed: Vec<_> = parse(text)
            .into_iter()
            .map(|r| {
                (
                    r.action,
                    r.class_fqn,
                    r.action_span.map(|(s, e)| text[s..e].to_owned()),
                    r.name,
                )
            })
            .collect();
        assert_eq!(
            parsed,
            [
                (
                    Some(("UserController".into(), "store".into())),
                    Some("App\\Http\\Controllers\\UserController".into()),
                    Some("UserController@store".into()),
                    Some("users.store".into()),
                ),
                (
                    Some(("ProfileController".into(), "show".into())),
                    Some("App\\Http\\Controllers\\Api\\ProfileController".into()),
                    Some("\\App\\Http\\Controllers\\Api\\ProfileController@show".into()),
                    None,
                ),
                (
                    Some(("SearchController".into(), "query".into())),
                    Some("App\\Http\\Controllers\\SearchController".into()),
                    Some("SearchController@query".into()),
                    None,
                ),
                (
                    Some(("UsesController".into(), "handle".into())),
                    Some("App\\Http\\Controllers\\UsesController".into()),
                    Some("UsesController@handle".into()),
                    Some("uses.handle".into()),
                ),
                (
                    Some(("FallbackController".into(), "handle".into())),
                    Some("App\\Http\\Controllers\\FallbackController".into()),
                    Some("FallbackController@handle".into()),
                    None,
                ),
                (
                    Some(("OrderController".into(), "create".into())),
                    Some("App\\Http\\Controllers\\Admin\\V1\\Sub\\OrderController".into()),
                    Some("Sub\\OrderController@create".into()),
                    None,
                ),
                (
                    Some(("InvoiceController".into(), "index".into())),
                    Some("App\\Http\\Controllers\\Billing\\InvoiceController".into()),
                    Some("InvoiceController".into()),
                    Some("invoices.index".into()),
                ),
                (
                    Some(("OrderController".into(), "index".into())),
                    Some("App\\Http\\Controllers\\OrderController".into()),
                    Some("index".into()),
                    None,
                ),
            ]
        );
    }

    #[test]
    fn calls_with_two_strings_are_not_routes() {
        let text = "<?php\nRoute::get('/a', function () {\n    Cache::get('users', 'none');\n    Http::post('https://a.test', 'body');\n    session()->get('cart', 'empty');\n    $request->get('page', 'one');\n});\n";
        assert!(parse(text).is_empty(), "{:?}", parse(text));
    }

    #[test]
    fn full_class_names_are_not_prefixed_again() {
        let text = "<?php\nRoute::get('/a', 'App\\Http\\Controllers\\HomeController@index');\n";
        assert_eq!(
            parse(text)[0].class_fqn.as_deref(),
            Some("App\\Http\\Controllers\\HomeController")
        );
    }
}
