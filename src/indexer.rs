use crate::Laravel;
use crate::index::RefKind;
use crate::php::{Kind, Token, tokenize};
use crate::project::{Lines, rel};
use crate::{casts, eloquent, keyrefs, related, resources, usages};
use openidea_plugin::Project;
use openidea_plugin::indexing::{Anchor, Document, DocumentIndexer, Edges};
use std::collections::{BTreeMap, BTreeSet};

pub const KEY: &str = "laravel-usages#";
pub const ACTION_KEY: &str = "laravel-action#";
pub const CONTAINER_METHOD_KEY: &str = "laravel-container-method#";

const DECLARES: [&str; 5] = ["class", "interface", "trait", "enum", "function"];

pub fn class_key(fqn: &str) -> String {
    format!("{KEY}{}", fqn.trim_start_matches('\\'))
}

pub fn action_symbol_key(fqn: &str, method: &str) -> String {
    format!("{ACTION_KEY}{}@{method}", fqn.trim_start_matches('\\'))
}

pub fn container_method_key(fqn: &str, method: &str) -> String {
    format!(
        "{CONTAINER_METHOD_KEY}{}::{}",
        fqn.trim_start_matches('\\'),
        method.to_ascii_lowercase()
    )
}

pub fn scope_key(model: &str, scope: &str) -> String {
    format!("{KEY}scope:{model}.{scope}")
}

fn ident(t: Option<&Token>) -> Option<&str> {
    match &t?.kind {
        Kind::Ident(s) => Some(s),
        _ => None,
    }
}

pub fn imports(text: &str) -> (String, BTreeMap<String, String>) {
    let toks = tokenize(text, 0, text.len());
    let mut namespace = String::new();
    let mut map = BTreeMap::new();
    let mut depth = 0usize;
    let mut i = 0;
    while i < toks.len() {
        match &toks[i].kind {
            Kind::Open('{') => depth += 1,
            Kind::Close('}') => depth = depth.saturating_sub(1),
            Kind::Ident(k) if depth == 0 && k == "namespace" => {
                if let Some(ns) = ident(toks.get(i + 1)) {
                    namespace = ns.trim_start_matches('\\').to_owned();
                }
            }
            Kind::Ident(k) if depth == 0 && k == "use" => {
                let end = (i..toks.len())
                    .find(|&j| toks[j].kind == Kind::Semicolon)
                    .unwrap_or(toks.len());
                read_use(&toks[i + 1..end], &mut map);
                i = end;
            }
            _ => {}
        }
        i += 1;
    }
    (namespace, map)
}

fn read_use(toks: &[Token], map: &mut BTreeMap<String, String>) {
    let skip = matches!(ident(toks.first()), Some("function" | "const"));
    let toks = if skip { &toks[1..] } else { toks };
    let Some(head) = ident(toks.first()) else {
        return;
    };
    let head = head.trim_start_matches('\\').trim_end_matches('\\');
    if toks.get(1).is_some_and(|t| t.kind == Kind::Open('{')) {
        let mut j = 2;
        while j < toks.len() {
            if let Some(part) = ident(toks.get(j)) {
                let full = format!("{head}\\{}", part.trim_start_matches('\\'));
                let alias = if ident(toks.get(j + 1)) == Some("as") {
                    j += 2;
                    ident(toks.get(j)).unwrap_or_default().to_owned()
                } else {
                    full.rsplit('\\').next().unwrap_or(&full).to_owned()
                };
                if !skip {
                    map.insert(alias, full);
                }
            }
            j += 1;
        }
        return;
    }
    let mut j = 0;
    while j < toks.len() {
        if let Some(path) = ident(toks.get(j)) {
            let full = path.trim_start_matches('\\').to_owned();
            let alias = if ident(toks.get(j + 1)) == Some("as") {
                j += 2;
                ident(toks.get(j)).unwrap_or_default().to_owned()
            } else {
                full.rsplit('\\').next().unwrap_or(&full).to_owned()
            };
            if !skip {
                map.insert(alias, full);
            }
        }
        j += 1;
    }
}

pub fn resolve(name: &str, namespace: &str, imports: &BTreeMap<String, String>) -> String {
    if let Some(full) = name.strip_prefix('\\') {
        return full.to_owned();
    }
    let (first, rest) = match name.split_once('\\') {
        Some((a, b)) => (a, Some(b)),
        None => (name, None),
    };
    if let Some(full) = imports.get(first) {
        return match rest {
            Some(rest) => format!("{full}\\{rest}"),
            None => full.clone(),
        };
    }
    if namespace.is_empty() {
        name.to_owned()
    } else {
        format!("{namespace}\\{name}")
    }
}

fn constant_like(name: &str) -> bool {
    name.len() > 1
        && name
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
}

pub fn class_usages(text: &str, cleaned: &str, prefixes: &[String]) -> Vec<(String, usize, usize)> {
    let (namespace, imported) = imports(text);
    let toks = tokenize(cleaned, 0, cleaned.len());
    let mut out = Vec::new();
    for (i, t) in toks.iter().enumerate() {
        let Kind::Ident(name) = &t.kind else {
            continue;
        };
        let short = name.rsplit('\\').next().unwrap_or(name);
        if !short.starts_with(|c: char| c.is_ascii_uppercase()) || constant_like(short) {
            continue;
        }
        let previous = i.checked_sub(1).map(|p| &toks[p]);
        if previous.is_some_and(|p| matches!(p.kind, Kind::ObjectOp | Kind::DoubleColon))
            || ident(previous).is_some_and(|p| DECLARES.contains(&p) || p == "namespace")
        {
            continue;
        }
        let called = toks.get(i + 1).is_some_and(|n| n.kind == Kind::Open('('));
        if called && ident(previous) != Some("new") {
            continue;
        }
        let fqn = resolve(name, &namespace, &imported);
        if !prefixes.iter().any(|p| fqn.starts_with(p.as_str())) {
            continue;
        }
        out.push((fqn, t.end - short.len(), t.end));
    }
    out
}

fn word_in_line(text: &str, line: u32, word: &str) -> Option<usize> {
    let start: usize = text
        .split_inclusive('\n')
        .take(line.saturating_sub(1) as usize)
        .map(str::len)
        .sum();
    let line_text = text[start..].lines().next()?;
    let at = crate::modelmap::first_offset(line_text, word)?;
    Some(start + at)
}

fn may_have_key_ref(text: &str) -> bool {
    let bytes = text.as_bytes();
    bytes.windows(6).any(|w| w.eq_ignore_ascii_case(b"config"))
        || bytes.windows(5).any(|w| w.eq_ignore_ascii_case(b"route"))
        || bytes.windows(3).any(|w| w == b"__(")
        || bytes.windows(5).any(|w| w.eq_ignore_ascii_case(b"trans"))
        || bytes.windows(4).any(|w| w.eq_ignore_ascii_case(b"lang"))
}

impl Laravel {
    #[cfg(test)]
    pub(crate) fn usage_edges(&mut self, path: &str, text: &str) -> Edges {
        let Some((project, root)) = self.laravel_project_fast(path) else {
            return Edges::default();
        };
        let own = rel(&root, path).replace('\\', "/");
        self.usage_edges_in(&project, &root, path, &own, text)
    }

    fn usage_edges_in(
        &mut self,
        project: &Project,
        root: &str,
        path: &str,
        own: &str,
        text: &str,
    ) -> Edges {
        let mut edges = Edges::default();
        if !usages::indexed(own) {
            return edges;
        }
        let blade = own.ends_with(".blade.php");
        let lines = Lines::new(text);
        let anchor = |key: String, start: usize, end: usize| Anchor {
            key,
            range: lines.range(text, start, end),
        };
        let composer = project.read_file("composer.json").unwrap_or_default();
        let prefixes: Vec<String> = casts::psr4(&composer)
            .into_iter()
            .map(|(namespace, _)| namespace)
            .filter(|n| !n.is_empty())
            .collect();
        let cleaned = usages::clean(text, blade);
        for (fqn, start, end) in class_usages(text, &cleaned, &prefixes) {
            edges.definitions.push(anchor(class_key(&fqn), start, end));
        }
        let scopes: Vec<(String, String)> = self
            .cache
            .get(RefKind::Scope, project, root)
            .iter()
            .filter_map(|e| {
                e.key
                    .split_once('.')
                    .map(|(m, s)| (m.to_owned(), s.to_owned()))
            })
            .collect();
        if !blade {
            for (model, scope) in &scopes {
                for (start, end) in eloquent::scope_calls(&cleaned, model, scope) {
                    edges
                        .definitions
                        .push(anchor(scope_key(model, scope), start, end));
                }
            }
        }
        if blade || !(own.starts_with("app/") || own.starts_with("database/")) {
            return edges;
        }
        let model = self.model_of_file(project, root, path);
        for symbol in resources::scan_text(own, text).symbols {
            let fqn = if symbol.namespace.is_empty() {
                symbol.name.clone()
            } else {
                format!("{}\\{}", symbol.namespace, symbol.name)
            };
            let is_model = model.as_deref() == Some(symbol.name.as_str());
            if !is_model && let Some(at) = word_in_line(text, symbol.line, &symbol.name) {
                edges
                    .markers
                    .push(anchor(class_key(&fqn), at, at + symbol.name.len()));
            }
            if !is_model {
                continue;
            }
            for method in &symbol.methods {
                let Some(scope) = crate::scope_name(method) else {
                    continue;
                };
                if let Some(at) = word_in_line(text, method.line, &method.name) {
                    edges.markers.push(anchor(
                        scope_key(&symbol.name, &scope),
                        at,
                        at + method.name.len(),
                    ));
                }
            }
        }
        edges
    }
}

impl Laravel {
    fn related_context(
        &mut self,
        project: &Project,
        root: &str,
        include_routes: bool,
        include_events: bool,
        include_casts: bool,
    ) -> related::Context {
        let models: BTreeMap<String, String> = self
            .cache
            .get(RefKind::Model, project, root)
            .iter()
            .map(|e| {
                let table = e
                    .detail
                    .as_deref()
                    .map(|d| d.trim_start_matches("table ").to_owned())
                    .unwrap_or_default();
                (e.key.clone(), table)
            })
            .collect();
        let routes = if include_routes {
            self.cache
                .get(RefKind::RouteAction, project, root)
                .iter()
                .filter_map(|e| {
                    let (class, method) = e.key.split_once('@')?;
                    let detail = e.detail.clone().unwrap_or_default();
                    let (head, name) = detail.split_once(" · ").unwrap_or((detail.as_str(), ""));
                    let (verb, uri) = head.split_once(' ').unwrap_or((head, ""));
                    let uri = if verb == "resource" {
                        crate::routetools::resource_route(uri, method)
                            .map(|(_, u)| u)
                            .unwrap_or_default()
                    } else {
                        uri.to_owned()
                    };
                    Some(related::RouteRef {
                        name: name.to_owned(),
                        uri,
                        action: format!("{class}@{method}"),
                    })
                })
                .collect()
        } else {
            Vec::new()
        };
        // Avoid VIEW_SLICE (2.5 s) scanning inside DocumentIndexer::index so the
        // single-threaded WASM actor never starves 50 ms edit-path calls.
        let (event_models, cast_models) = if include_events || include_casts {
            let scan = self.store(root).scan();
            (
                if include_events {
                    related::event_models(&scan, &models)
                } else {
                    BTreeMap::new()
                },
                if include_casts {
                    related::cast_models(&scan, &models)
                } else {
                    BTreeMap::new()
                },
            )
        } else {
            (BTreeMap::new(), BTreeMap::new())
        };
        related::Context {
            models,
            routes,
            event_models,
            cast_models,
            route_root_ns: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn related_edges(&mut self, path: &str, text: &str) -> Edges {
        let Some((project, root)) = self.laravel_project_fast(path) else {
            return Edges::default();
        };
        let own = rel(&root, path).replace('\\', "/");
        self.related_edges_in(&project, &root, &own, text)
    }

    fn related_edges_in(&mut self, project: &Project, root: &str, own: &str, text: &str) -> Edges {
        let mut edges = Edges::default();
        let module_file = crate::modules::is_route_or_controller_path(own);
        if !(usages::indexed(own) || module_file) {
            return edges;
        }
        let is_route_file = own.starts_with("routes/") || own.contains("/Routes/");
        let route_root_ns = self.module_route_namespace(project, root, own);
        let ctx = if is_route_file || own.starts_with("Modules/") {
            related::Context {
                route_root_ns,
                ..Default::default()
            }
        } else {
            let include_routes = own.starts_with("tests/");
            let include_events = own.starts_with("app/Events/")
                || own.starts_with("app/Listeners/")
                || own.starts_with("app/Jobs/")
                || own.starts_with("app/Mail/")
                || own.starts_with("app/Notifications/");
            let include_casts =
                own.starts_with("app/") && !own.starts_with("app/Http/Controllers/");
            let mut ctx =
                self.related_context(project, root, include_routes, include_events, include_casts);
            ctx.route_root_ns = route_root_ns;
            ctx
        };
        let found = related::zoned(related::find(own, text, &ctx), own);
        let lines = Lines::new(text);
        let anchor = |(key, start, end): (String, usize, usize)| Anchor {
            key,
            range: lines.range(text, start, end),
        };
        edges.markers = found.markers.into_iter().map(anchor).collect();
        edges.definitions = found.definitions.into_iter().map(anchor).collect();
        edges
    }

    /// Controller method declarations (`definitions`) and route actions (`references`)
    /// share `laravel-action#{fqn}@{method}`, so OpenIDEA's Show Usages / ⌘+click on a
    /// controller method declaration (`include_declaration = false`) jumps straight to
    /// the route action(s).
    fn action_edges_in(&self, project: &Project, root: &str, own: &str, text: &str) -> Edges {
        let mut edges = Edges::default();
        if !own.ends_with(".php") || own.ends_with(".blade.php") {
            return edges;
        }
        let lines = Lines::new(text);
        if own.starts_with("routes/") || own.contains("/Routes/") {
            let root_ns = self
                .module_route_namespace(project, root, own)
                .unwrap_or_else(|| crate::index::routes::APP_CONTROLLERS.to_owned());
            for route in crate::index::parse_routes_with_root(text, &root_ns) {
                let Some((class, method)) = &route.action else {
                    continue;
                };
                let fqn = route.class_fqn.as_deref().unwrap_or(class);
                let span = route
                    .action_span
                    .and_then(|(s, e)| {
                        let raw = text.get(s..e)?;
                        if let Some(at) = raw.find('@') {
                            let ms = s + at + 1;
                            (ms < e).then_some((ms, e))
                        } else if raw == method {
                            Some((s, e))
                        } else {
                            None
                        }
                    })
                    .or(route.uri)
                    .unwrap_or((route.start, route.end));
                if span.0 < span.1 {
                    edges.references.push(Anchor {
                        key: action_symbol_key(fqn, method),
                        range: lines.range(text, span.0, span.1),
                    });
                }
            }
            return edges;
        }
        if own.starts_with("app/Http/Controllers/") || own.contains("/Http/Controllers/") {
            let Some(class) = crate::index::parse_class(text) else {
                return edges;
            };
            let (namespace, _) = imports(text);
            let fqn = if namespace.is_empty() {
                class.name.clone()
            } else {
                format!("{namespace}\\{}", class.name)
            };
            for method in class
                .methods
                .iter()
                .filter(|m| m.public && !m.name.starts_with("__"))
            {
                let end = method.start + method.name.len();
                if method.start < end {
                    edges.definitions.push(Anchor {
                        key: action_symbol_key(&fqn, &method.name),
                        range: lines.range(text, method.start, end),
                    });
                }
            }
        }
        edges
    }

    /// Method declarations (`definitions`) and container-resolved calls (`references`)
    /// share `laravel-container-method#{fqn}::{method}` (lowercased method name) so
    /// OpenIDEA's Find Usages / Show Usages includes `app(Foo::class)->bar()` callers,
    /// including calls that resolve to an ancestor class or trait method.
    fn container_edges_in(&self, project: &Project, own: &str, text: &str) -> Edges {
        let mut edges = Edges::default();
        if !own.ends_with(".php") {
            return edges;
        }
        let blade = own.ends_with(".blade.php");
        let lines = Lines::new(text);
        if !blade {
            for method in crate::container::declared_methods(text) {
                edges.definitions.push(Anchor {
                    key: container_method_key(&method.class_fqn, &method.name),
                    range: lines.range(text, method.start, method.end),
                });
            }
        }
        let found = if blade {
            let cleaned = usages::clean(text, true);
            crate::container::calls(&cleaned)
        } else {
            crate::container::calls(text)
        };
        if found.is_empty() {
            return edges;
        }
        let project_map = crate::container::project_psr4_map(project);
        let mut type_cache = BTreeMap::new();
        for call in found {
            let range = lines.range(text, call.start, call.end);
            edges.references.push(Anchor {
                key: container_method_key(&call.class_fqn, &call.method),
                range,
            });
            if let Some(decl) = crate::container::declaring_fqn(
                project,
                &project_map,
                &mut type_cache,
                &call.class_fqn,
                &call.method,
            ) && !decl.eq_ignore_ascii_case(&call.class_fqn)
            {
                edges.references.push(Anchor {
                    key: container_method_key(&decl, &call.method),
                    range,
                });
            }
        }
        edges
    }
}

impl Laravel {
    #[cfg(test)]
    pub(crate) fn key_edges(&mut self, path: &str, text: &str) -> Edges {
        let Some((project, root)) = self.laravel_project_fast(path) else {
            return Edges::default();
        };
        let own = rel(&root, path).replace('\\', "/");
        self.key_edges_in(&project, &root, &own, text)
    }

    fn key_edges_in(&mut self, project: &Project, root: &str, own: &str, text: &str) -> Edges {
        let mut edges = Edges::default();
        let lines = Lines::new(text);
        let anchor = |(key, start, end): keyrefs::Found| Anchor {
            key,
            range: lines.range(text, start, end),
        };
        let mut definitions = Vec::new();
        let is_route_file = own.starts_with("routes/") || own.contains("/Routes/");
        if is_route_file {
            definitions.extend(keyrefs::route_definitions(text));
        } else if keyrefs::config_file(own).is_some() {
            for file in crate::modules::config_prefixes(project, own) {
                definitions.extend(keyrefs::array_definitions(keyrefs::CONFIG, &file, text));
            }
        } else if let Some(file) = keyrefs::translation_file(own) {
            definitions.extend(keyrefs::array_definitions(
                keyrefs::TRANSLATION,
                &file,
                text,
            ));
            edges.definitions = definitions.into_iter().map(anchor).collect();
            return edges;
        }
        edges.definitions = definitions.into_iter().map(anchor).collect();
        // Route definition files match may_have_key_ref via `Route::` but must not
        // rebuild the full route index during DocumentIndexer.
        if is_route_file {
            return edges;
        }
        {
            let store = self.store(root);
            store.ensure_roots(project);
            store.ensure_modules(project, root);
            if !store.tracks(own) {
                return edges;
            }
            store.set_config_usages(own, text);
        }
        if !may_have_key_ref(text) {
            return edges;
        }
        let blade = own.ends_with(".blade.php");
        let scope = crate::scope_of(text);
        let mut known: BTreeMap<RefKind, BTreeSet<String>> = BTreeMap::new();
        let found = keyrefs::references(text, blade, &scope, |kind, key| {
            known
                .entry(kind)
                .or_insert_with(|| self.literal_keys(kind, project, root))
                .contains(key)
        });
        edges.references = found.into_iter().map(anchor).collect();
        edges
    }

    fn literal_keys(&mut self, kind: RefKind, project: &Project, root: &str) -> BTreeSet<String> {
        self.cache
            .get(kind, project, root)
            .iter()
            .filter(|e| {
                let own = rel(root, &e.location.path).replace('\\', "/");
                let range = e.location.range;
                match kind {
                    RefKind::Route => {
                        (own.starts_with("routes/") || own.contains("/Routes/"))
                            && !e
                                .detail
                                .as_deref()
                                .is_some_and(|d| d.starts_with("resource "))
                            && range.start.line == range.end.line
                            && keyrefs::route_literal_holds(
                                &e.key,
                                range.end.character.saturating_sub(range.start.character),
                            )
                    }
                    RefKind::Config => {
                        keyrefs::config_file(&own).is_some()
                            && range != Default::default()
                            && !keyrefs::last_segment(&e.key).is_empty()
                    }
                    RefKind::Translation => keyrefs::translation_file(&own).is_some(),
                    _ => false,
                }
            })
            .map(|e| e.key.clone())
            .collect()
    }
}

impl DocumentIndexer for Laravel {
    fn index(&mut self, doc: &Document) -> Edges {
        let path = crate::project::plain_path(&doc.path).into_owned();
        let Some((project, root)) = self.laravel_project_fast(&path) else {
            return Edges::default();
        };
        let own = rel(&root, &path).replace('\\', "/");
        if (own.starts_with("vendor/") && keyrefs::config_file(&own).is_none())
            || own.starts_with("storage/")
            || own.starts_with("bootstrap/cache/")
            || own.starts_with("node_modules/")
        {
            return Edges::default();
        }
        let mut edges = self.usage_edges_in(&project, &root, &path, &own, &doc.text);
        let related = self.related_edges_in(&project, &root, &own, &doc.text);
        edges.markers.extend(related.markers);
        edges.definitions.extend(related.definitions);
        let actions = self.action_edges_in(&project, &root, &own, &doc.text);
        edges.definitions.extend(actions.definitions);
        edges.references.extend(actions.references);
        let container = self.container_edges_in(&project, &own, &doc.text);
        edges.definitions.extend(container.definitions);
        edges.references.extend(container.references);
        let keys = self.key_edges_in(&project, &root, &own, &doc.text);
        edges.definitions.extend(keys.definitions);
        edges.references.extend(keys.references);
        edges
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_namespace_imports_aliases_and_groups() {
        let text = "<?php\nnamespace App\\Http\\Controllers;\n\nuse App\\Models\\Order;\nuse App\\Models\\{Item, User as Customer};\nuse function strlen;\nuse Illuminate\\Support\\Facades\\Cache as Store;\n\nclass A {}\n";
        let (ns, map) = imports(text);
        assert_eq!(ns, "App\\Http\\Controllers");
        assert_eq!(map["Order"], "App\\Models\\Order");
        assert_eq!(map["Item"], "App\\Models\\Item");
        assert_eq!(map["Customer"], "App\\Models\\User");
        assert_eq!(map["Store"], "Illuminate\\Support\\Facades\\Cache");
        assert!(!map.contains_key("strlen"));
        assert_eq!(resolve("Order", &ns, &map), "App\\Models\\Order");
        assert_eq!(resolve("Customer", &ns, &map), "App\\Models\\User");
        assert_eq!(resolve("\\App\\Jobs\\Ship", &ns, &map), "App\\Jobs\\Ship");
        assert_eq!(resolve("Local", &ns, &map), "App\\Http\\Controllers\\Local");
    }

    #[test]
    fn finds_class_usages_in_code_only() {
        let text = "<?php\nnamespace App\\Http\\Controllers;\n\nuse App\\Models\\Order;\nuse Illuminate\\Support\\Facades\\Cache;\n\n// Order::all();\nclass OrderController extends Controller\n{\n    public function show(Order $order): OrderResource\n    {\n        $x = 'App\\Models\\Order';\n        Cache::get('k');\n        $order->Order;\n        new \\App\\Jobs\\Ship($order);\n        return Order::query()->first() instanceof Order ? 1 : PHP_EOL;\n    }\n}\n";
        let cleaned = usages::clean(text, false);
        let found = class_usages(text, &cleaned, &["App\\".to_owned()]);
        let names: Vec<(&str, &str)> = found
            .iter()
            .map(|(fqn, s, e)| (fqn.as_str(), &text[*s..*e]))
            .collect();
        assert_eq!(
            names,
            [
                ("App\\Http\\Controllers\\Controller", "Controller"),
                ("App\\Models\\Order", "Order"),
                ("App\\Http\\Controllers\\OrderResource", "OrderResource"),
                ("App\\Jobs\\Ship", "Ship"),
                ("App\\Models\\Order", "Order"),
                ("App\\Models\\Order", "Order"),
            ]
        );
    }
}
