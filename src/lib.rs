mod artisan;
mod audit;
mod blade_syntax;
mod casts;
mod checks;
mod closures;
mod completions;
mod configfiles;
mod container;
mod creates;
mod devtools;
mod directives;
mod dotenv;
mod eloquent;
mod enums;
mod factories;
mod formrequest;
mod framework;
mod helpers;
mod hierarchy;
mod hovers;
mod hubtabs;
mod index;
mod indexadvice;
mod indexer;
mod inlays;
mod inspect;
mod inspections;
mod keyrefs;
mod logs;
mod mcp;
mod members;
mod missing;
mod modeldoc;
mod modelmap;
mod modules;
mod namespaces;
mod objects;
mod panels;
mod pest;
mod php;
mod project;
mod projectfiles;
mod queries;
mod querysql;
mod refs;
mod relations;
use relations::Shape;
mod related;
mod relsnips;
mod renames;
mod resources;
mod routetools;
mod runner;
mod runtime;
mod schemadiff;
mod sections;
mod security;
mod securityscan;
mod snippets;
mod statics;
mod toolconfig;
mod tools;
mod unused;
mod upgrade;
mod usages;

use audit::Logged;
use index::{Cache, Entry, RefKind, is_model, parse_class};
use openidea_plugin::hover::{Hover, HoverProvider};
use openidea_plugin::inlay_hints::{InlayHint, InlayHints};
use openidea_plugin::providers::{CodeAction, CompletionItem, Document, LineMarker, Providers};
use openidea_plugin::text::{offset, position};
use openidea_plugin::{
    Context, Diagnostic, Error, Event, EventKind, Invocation, Location, Position, Project, Range,
    Severity, StatusItem, TextEdit, host,
};
use php::{StringArg, is_blade};
use project::{Lines, join, project_of};
use refs::{Scope, Segment, Want};
use std::collections::{BTreeMap, BTreeSet};

const MAX_COMPLETIONS: usize = 500;
const STATUS_ID: &str = "laravel";
const USAGE_FILES: usize = 300;
const MANY_CHANGES: usize = 200;
const WATCHED: [&str; 17] = [
    "app/**",
    "Modules/**",
    "routes/**",
    "config/**",
    "database/**",
    "resources/**",
    "lang/**",
    "tests/**",
    "bootstrap/app.php",
    "bootstrap/providers.php",
    "bootstrap/cache/routes-v7.php",
    "composer.lock",
    "vendor/composer/installed.json",
    "modules_statuses.json",
    "_ide_helper_models.php",
    ".env",
    ".env.example",
];

pub(crate) fn scope_name(method: &resources::Method) -> Option<String> {
    if let Some(rest) = method.name.strip_prefix("scope")
        && rest.chars().next().is_some_and(char::is_uppercase)
    {
        let mut chars = rest.chars();
        let first = chars.next()?;
        return Some(first.to_lowercase().chain(chars).collect());
    }
    method
        .attributes
        .iter()
        .any(|a| resources::short(&a.name) == "Scope")
        .then(|| method.name.clone())
}

type References = Vec<(Segment, StringArg)>;

type HubTables = std::rc::Rc<Vec<(&'static str, sections::Table)>>;
type CachedFindings = (usize, u64, u8, std::rc::Rc<Vec<checks::Finding>>);
type TranslationIndex = (BTreeSet<String>, BTreeMap<String, BTreeSet<String>>);

#[derive(Default)]
pub struct Laravel {
    cache: Cache,
    projects: BTreeMap<String, bool>,
    commands: BTreeMap<String, std::rc::Rc<Vec<artisan::Command>>>,
    saved: Vec<renames::Saved>,
    originals: BTreeMap<String, String>,
    analysis: BTreeMap<String, Vec<Diagnostic>>,
    warned: BTreeSet<String>,
    pest: BTreeMap<String, pest::Names>,
    mcp_synced: BTreeMap<String, String>,
    helpers_synced: BTreeMap<String, bool>,
    ide_helper: BTreeMap<String, std::rc::Rc<eloquent::IdeHelperIndex>>,
    listed: BTreeMap<String, (u64, Vec<String>)>,
    hub_pending: Option<hubtabs::Pending>,
    hub_synced: BTreeSet<String>,
    hub_tables: Option<(String, HubTables)>,
    facts_cache: BTreeMap<String, std::rc::Rc<checks::Parts>>,
    findings_cache: BTreeMap<String, CachedFindings>,
    live: BTreeMap<String, u64>,
    blade_published: BTreeSet<String>,
    files: BTreeMap<String, projectfiles::Store>,
    stamps: BTreeMap<String, Option<(u64, Option<u64>)>>,
    last_stat_check: BTreeMap<String, std::time::Instant>,
    statuses: BTreeMap<String, String>,
    modules: BTreeMap<String, Vec<modules::Module>>,
}

const EVENT_SLICE: std::time::Duration = std::time::Duration::from_millis(15);
const WARM_SLICE: std::time::Duration = std::time::Duration::from_millis(25);
const REFRESH_BUDGET: std::time::Duration = std::time::Duration::from_millis(350);
pub(crate) const VIEW_SLICE: std::time::Duration = std::time::Duration::from_millis(350);

pub(crate) fn line_has_quote(text: &str, cursor: usize) -> bool {
    let cursor = cursor.min(text.len());
    if !text.is_char_boundary(cursor) {
        return true;
    }
    let start = text[..cursor].rfind('\n').map_or(0, |i| i + 1);
    let end = text[cursor..].find('\n').map_or(text.len(), |i| cursor + i);
    let line = &text[start..end];
    line.contains('\'') || line.contains('"')
}

fn invalidates_facts(rel_path: &str) -> bool {
    let norm = rel_path.replace('\\', "/");
    if matches!(
        norm.as_str(),
        "_ide_helper_models.php" | "composer.json" | "modules_statuses.json"
    ) || norm.to_ascii_lowercase().contains("enum")
    {
        return true;
    }
    RefKind::affected_by(&norm).into_iter().any(|k| {
        matches!(
            k,
            RefKind::Model | RefKind::Relation | RefKind::Column | RefKind::Config
        )
    })
}

fn kebab(name: &str) -> String {
    let mut out = String::new();
    for (i, c) in name.chars().enumerate() {
        if c.is_uppercase() {
            if i > 0 {
                out.push('-');
            }
            out.extend(c.to_lowercase());
        } else {
            out.push(c);
        }
    }
    out
}

fn studly(name: &str) -> String {
    name.split(['-', '_'])
        .map(|p| {
            let mut c = p.chars();
            c.next()
                .map(|f| f.to_uppercase().collect::<String>() + c.as_str())
                .unwrap_or_default()
        })
        .collect()
}

fn related_candidates(rel: &str) -> Vec<String> {
    let class_to_view = |prefix: &str, views: &str| {
        rel.strip_prefix(prefix)
            .and_then(|r| r.strip_suffix(".php"))
            .map(|r| {
                let parts: Vec<String> = r.split('/').map(kebab).collect();
                format!("{views}{}.blade.php", parts.join("/"))
            })
    };
    let view_to_class = |views: &str, prefix: &str| {
        rel.strip_prefix(views)
            .and_then(|r| r.strip_suffix(".blade.php"))
            .map(|r| {
                let parts: Vec<String> = r.split('/').map(studly).collect();
                format!("{prefix}{}.php", parts.join("/"))
            })
    };
    let mut out = Vec::new();
    out.extend(class_to_view("app/Livewire/", "resources/views/livewire/"));
    out.extend(class_to_view(
        "app/Http/Livewire/",
        "resources/views/livewire/",
    ));
    out.extend(class_to_view(
        "app/View/Components/",
        "resources/views/components/",
    ));
    out.extend(view_to_class("resources/views/livewire/", "app/Livewire/"));
    out.extend(view_to_class(
        "resources/views/livewire/",
        "app/Http/Livewire/",
    ));
    out.extend(view_to_class(
        "resources/views/components/",
        "app/View/Components/",
    ));
    if let Some(r) = rel
        .strip_prefix("resources/views/livewire/")
        .and_then(|r| r.strip_suffix("/index.blade.php"))
    {
        let parts: Vec<String> = r.split('/').map(studly).collect();
        out.push(format!("app/Livewire/{}.php", parts.join("/")));
    }
    out
}

pub(crate) fn string_refs(text: &str, blade: bool) -> Vec<(RefKind, String, bool)> {
    let scope = scope_of(text);
    let mut out = Vec::new();
    for arg in php::args_in(text, blade) {
        for seg in refs::segments(&arg, &scope) {
            let Want::Kind(kind) = seg.want else {
                continue;
            };
            let Some(value) = arg.value.get(seg.start..seg.end) else {
                continue;
            };
            out.push((kind, value.to_owned(), arg.closed && !arg.concat));
        }
    }
    out
}

fn scope_of(text: &str) -> Scope {
    match parse_class(text) {
        Some(class) => Scope {
            model: is_model(&class),
            class: Some(class.name),
        },
        None => Scope::default(),
    }
}

fn word_start(text: &str) -> usize {
    text.char_indices()
        .rev()
        .find(|(_, c)| !(c.is_alphanumeric() || *c == '_'))
        .map_or(0, |(i, c)| i + c.len_utf8())
}

fn pivot_access(text: &str, cursor: usize) -> Option<(String, usize)> {
    let before = text.get(..cursor)?;
    let start = word_start(before);
    let head = before[..start].strip_suffix("->")?;
    let head = head.strip_suffix('?').unwrap_or(head);
    let accessor_start = word_start(head);
    let accessor = &head[accessor_start..];
    let lead = &head[..accessor_start];
    let lead = lead.strip_suffix("->")?;
    let lead = lead.strip_suffix('?').unwrap_or(lead);
    let valid = !accessor.is_empty()
        && !accessor.starts_with(|c: char| c.is_ascii_digit())
        && lead.ends_with(|c: char| c.is_alphanumeric() || c == '_' || c == ')' || c == ']');
    valid.then(|| (accessor.to_owned(), start))
}

fn is_env_file(path: &str) -> bool {
    path.rsplit(['/', '\\'])
        .next()
        .is_some_and(|name| name == ".env" || name.starts_with(".env."))
}

fn schema_properties(doc: &Document, call_start: usize) -> Vec<Entry> {
    let tokens = php::tokenize(&doc.text, 0, doc.text.len());
    let Some(open) = tokens.iter().position(|t| t.start == call_start) else {
        return Vec::new();
    };
    let mut depth = 0usize;
    let mut end = doc.text.len();
    for t in &tokens[open..] {
        match t.kind {
            php::Kind::Open(_) => depth += 1,
            php::Kind::Close(_) => {
                depth -= 1;
                if depth == 0 {
                    end = t.start;
                    break;
                }
            }
            _ => {}
        }
    }
    let lines = Lines::new(&doc.text);
    php::string_args(&tokens)
        .into_iter()
        .filter(|a| {
            a.start > call_start
                && a.end < end
                && a.callee.name == "property"
                && a.param.as_deref() == Some("property")
        })
        .map(|a| {
            Entry::new(
                a.value,
                Some("property".into()),
                &doc.path,
                lines.range(&doc.text, a.start, a.end),
            )
        })
        .collect()
}

fn path_params(doc: &Document, before: usize) -> Vec<Entry> {
    let lines = Lines::new(&doc.text);
    let Some(path) = php::args_in(&doc.text, false)
        .into_iter()
        .rfind(|a| a.start < before && a.param.as_deref() == Some("path"))
    else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut rest = path.value.as_str();
    while let Some(open) = rest.find('{') {
        let Some(close) = rest[open..].find('}') else {
            break;
        };
        let name = rest[open + 1..open + close].trim_end_matches('?');
        out.push(Entry::new(
            name,
            Some(path.value.clone()),
            &doc.path,
            lines.range(&doc.text, path.start, path.end),
        ));
        rest = &rest[open + close..];
    }
    out
}

fn object_items(members: &objects::Members, typed: &str, replace: Range) -> Vec<CompletionItem> {
    let lower = typed.to_lowercase();
    let mut out = Vec::new();
    let mut field = |name: &str, detail: String, rank: &str| {
        if name.to_lowercase().contains(&lower) {
            out.push(CompletionItem {
                detail: Some(detail),
                replace: Some(replace),
                sort_text: Some(format!("{rank}{name}")),
                ..CompletionItem::new(name, openidea_plugin::providers::CompletionKind::Field)
            });
        }
    };
    if members.kind == "enum" {
        field(
            "name",
            format!("string · case name of {}", members.name),
            "0",
        );
        if let Some(backed) = &members.backed {
            field("value", format!("{backed} · backed value"), "0");
        }
    }
    for (name, ty) in &members.properties {
        let detail = if ty.is_empty() {
            members.name.clone()
        } else {
            ty.clone()
        };
        field(name, detail, "1");
    }
    let methods: Vec<(&str, &str)> = members
        .methods
        .iter()
        .filter(|(_, _, is_static)| !is_static)
        .map(|(n, s, _)| (n.as_str(), s.as_str()))
        .collect();
    let mut calls = relations::method_items(&methods, &members.name, typed, replace);
    for item in &mut calls {
        item.sort_text = item.sort_text.take().map(|s| format!("2{s}"));
    }
    out.extend(calls);
    out
}

fn short_model(name: &str) -> &str {
    name.trim_start_matches('\\')
        .rsplit('\\')
        .next()
        .unwrap_or(name)
}

fn range_contains(range: Range, pos: Position) -> bool {
    let at = (pos.line, pos.character);
    let start = (range.start.line, range.start.character);
    let end = (range.end.line, range.end.character);
    start <= at && at <= end
}

fn relation_target(detail: Option<&str>) -> Option<String> {
    let d = detail?;
    Some(d[d.find('(')? + 1..d.find(')')?].to_owned())
}

fn tag_at(
    text: &str,
    cursor: usize,
    prefixes: &[(&str, RefKind)],
) -> Option<(RefKind, usize, usize)> {
    let name_char = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | ':');
    let start = text[..cursor]
        .rfind(|c: char| !name_char(c))
        .map_or(0, |i| i + 1);
    let end = text[cursor..]
        .find(|c: char| !name_char(c))
        .map_or(text.len(), |i| cursor + i);
    let lt = text[..start].rfind('<')?;
    let tag = &text[lt..end];
    for (prefix, kind) in prefixes {
        let name_start = lt + prefix.len();
        if tag.starts_with(prefix)
            && !text[lt..start].contains(char::is_whitespace)
            && name_start <= cursor
        {
            return Some((*kind, name_start, end));
        }
    }
    None
}

const TAGS: [(&str, RefKind); 2] = [
    ("<x-", RefKind::Component),
    ("<livewire:", RefKind::Livewire),
];

impl Laravel {
    fn project_symbols(&mut self, root: &str) -> std::rc::Rc<Vec<hierarchy::ProjectSymbol>> {
        self.store(root).symbols()
    }

    pub(crate) fn store(&mut self, root: &str) -> &mut projectfiles::Store {
        self.files.entry(root.to_owned()).or_default()
    }

    pub(crate) fn read_project(
        &mut self,
        project: &Project,
        root: &str,
        budget: std::time::Duration,
    ) -> bool {
        let store = self.store(root);
        store.ready() || store.advance(project, root, budget)
    }

    fn usages_ready(&self, root: &str) -> bool {
        self.files.get(root).is_some_and(projectfiles::Store::ready)
    }

    pub(crate) fn laravel_project_fast(&mut self, path: &str) -> Option<(Project, String)> {
        let project = project_of(path)?;
        let root = project.root().ok()?;
        let laravel = match self.projects.get(&root) {
            Some(known) => *known,
            None => {
                let known = project::is_laravel(&project);
                self.projects.insert(root.clone(), known);
                if known {
                    self.show_status(&project, &root);
                }
                known
            }
        };
        laravel.then_some((project, root))
    }

    fn laravel_project(&mut self, path: &str) -> Option<(Project, String)> {
        self.laravel_project_fast(path)
    }

    pub(crate) fn ide_helper_index(
        &mut self,
        project: &Project,
        root: &str,
    ) -> std::rc::Rc<eloquent::IdeHelperIndex> {
        if let Some(cached) = self.ide_helper.get(root) {
            return cached.clone();
        }
        let parsed = match project.read_file("_ide_helper_models.php") {
            Ok(text) => eloquent::IdeHelperIndex::parse(&text),
            Err(_) => eloquent::IdeHelperIndex::default(),
        };
        let rc = std::rc::Rc::new(parsed);
        self.ide_helper.insert(root.to_owned(), rc.clone());
        rc
    }

    fn ide_helper_entries(
        &mut self,
        project: &Project,
        root: &str,
        fqn: &str,
        short: &str,
        relation_names: &BTreeSet<String>,
    ) -> Vec<Entry> {
        let index = self.ide_helper_index(project, root);
        let props = index.get(fqn, short);
        if props.is_empty() {
            return Vec::new();
        }
        let abs_path = project::join(root, "_ide_helper_models.php");
        let mut seen = BTreeSet::new();
        let mut out = Vec::new();
        for prop in props {
            let lower = prop.name.to_ascii_lowercase();
            if prop.name.is_empty() || relation_names.contains(&lower) || !seen.insert(lower) {
                continue;
            }
            out.push(Entry::new(
                prop.name.clone(),
                Some(format!("{} · _ide_helper_models", prop.ty)),
                &abs_path,
                prop.range,
            ));
        }
        out
    }

    fn index_in_background(&mut self, path: &str, deadline: std::time::Instant) {
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() {
            return;
        }
        if let Some((project, root)) = self.laravel_project_fast(path)
            && (!self.cache.has_framework(&root)
                || !self.facts_ready(&root)
                || !self.usages_ready(&root))
        {
            let _task = host::begin_task("Indexing the Laravel project", false);
            if self.warm_up(&project, &root, left) {
                let read_left = deadline
                    .saturating_duration_since(std::time::Instant::now())
                    .min(EVENT_SLICE);
                if !read_left.is_zero() {
                    self.read_project(&project, &root, read_left);
                }
            }
        }
    }

    fn warm_up(&mut self, project: &Project, root: &str, budget: std::time::Duration) -> bool {
        let _task = (!self.cache.has_framework(root))
            .then(|| host::begin_task("Indexing the Laravel project", false));
        let deadline = std::time::Instant::now() + budget;
        if !self.cache.warm_until(project, root, deadline) || std::time::Instant::now() >= deadline
        {
            return false;
        }
        if self.cache.built_len(root, RefKind::Model).is_some() {
            self.cached_facts(project, root);
        }
        std::time::Instant::now() < deadline
    }

    fn unreported_changes_throttled(&mut self, project: &Project, root: &str) -> Vec<String> {
        if self
            .last_stat_check
            .get(root)
            .is_some_and(|t| t.elapsed() < std::time::Duration::from_secs(2))
        {
            return Vec::new();
        }
        self.unreported_changes(project, root)
    }

    fn unreported_changes(&mut self, project: &Project, root: &str) -> Vec<String> {
        self.last_stat_check
            .insert(root.to_owned(), std::time::Instant::now());
        let mut changed = Vec::new();
        for relative in WATCHED.iter().filter(|glob| !glob.contains('*')) {
            let path = join(root, relative);
            let stamp = project.stat(&path).ok().map(|s| (s.size, s.modified));
            if self
                .stamps
                .insert(path.clone(), stamp)
                .is_some_and(|before| before != stamp)
            {
                changed.push(path);
            }
        }
        for path in &changed {
            self.disk_changed(path);
            self.stamps.insert(
                path.clone(),
                project.stat(path).ok().map(|s| (s.size, s.modified)),
            );
        }
        changed
    }

    fn show_status(&mut self, project: &Project, root: &str) {
        let text = self
            .statuses
            .entry(root.to_owned())
            .or_insert_with(|| {
                project::laravel_version(project)
                    .map_or("Laravel".to_owned(), |v| format!("Laravel {v}"))
            })
            .clone();
        let item = StatusItem {
            text,
            tooltip: Some("Laravel OpenIdea — click to refresh the index".into()),
            command: Some("refresh-index".into()),
        };
        let _ = host::set_window_status_item(STATUS_ID, &item);
    }

    pub(crate) fn status_for(&mut self, path: &str) {
        if let Some((project, root)) = self.laravel_project(path) {
            self.show_status(&project, &root);
        }
    }

    fn forget_everything(&mut self) {
        self.hub_tables = None;
        self.facts_cache.clear();
        self.findings_cache.clear();
        self.last_stat_check.clear();
        self.ide_helper.clear();
        self.helpers_synced.clear();
        self.files.clear();
        self.originals.clear();
        self.live.clear();
        self.modules.clear();
        self.cache.clear();
    }

    fn absolute(&self, path: &str) -> String {
        if runner::is_windows_root(path) || path.starts_with('/') {
            return path.to_owned();
        }
        self.projects
            .iter()
            .filter(|(_, laravel)| **laravel)
            .map(|(root, _)| join(root, path))
            .find(|p| project_of(p).is_some())
            .unwrap_or_else(|| path.to_owned())
    }

    fn disk_changed(&mut self, path: &str) -> bool {
        let Some(project) = project_of(path) else {
            return false;
        };
        let Ok(root) = project.root() else {
            return false;
        };
        let rel_path = project::rel(&root, path).replace('\\', "/");
        self.hub_tables = None;
        if rel_path == "_ide_helper_models.php" {
            self.ide_helper.remove(&root);
        }
        if rel_path == "config/auth.php"
            || (rel_path.contains("Providers/") && rel_path.ends_with("Provider.php"))
        {
            self.helpers_synced.remove(&root);
        }
        if invalidates_facts(&rel_path) {
            self.facts_cache.remove(&root);
            self.findings_cache.clear();
        } else {
            self.findings_cache.remove(path);
        }
        self.live.remove(path);
        self.stamps.remove(path);
        if rel_path == "composer.lock" && self.statuses.remove(&root).is_some() {
            self.show_status(&project, &root);
        }
        self.reindex_usages(&project, &root, path);
        self.forget_commands(&root, path);
        self.invalidate_modules(&root, path);
        self.cache.invalidate(&root, path);
        if rel_path.contains("tests/") {
            self.pest.remove(&root);
        }
        match project.read_file(path) {
            Ok(text) => {
                self.remember_original(&root, path, &text, true);
                true
            }
            Err(_) => {
                self.originals.remove(&renames::path_key(path));
                false
            }
        }
    }

    fn forget_commands(&mut self, root: &str, path: &str) {
        let rel_path = project::rel(root, path).replace('\\', "/");
        let packages = matches!(
            rel_path.as_str(),
            "vendor/composer/autoload_classmap.php"
                | "vendor/composer/installed.json"
                | "composer.lock"
        );
        if packages || rel_path.starts_with("app/") && rel_path.ends_with(".php") {
            self.commands.remove(root);
        }
    }

    pub(crate) fn modules_for(&mut self, project: &Project, root: &str) -> &[modules::Module] {
        self.modules
            .entry(root.to_owned())
            .or_insert_with(|| modules::discover(project, root))
    }

    pub(crate) fn module_route_namespace(
        &self,
        project: &Project,
        root: &str,
        own: &str,
    ) -> Option<String> {
        let (mod_root, fallback) = modules::route_file_source(own)?;
        if let Some(ns) = self
            .modules
            .get(root)
            .and_then(|mods| modules::namespace_for_route_file(own, mods))
        {
            return Some(ns);
        }
        let provider = format!("{mod_root}/Providers/RouteServiceProvider.php");
        let name = mod_root.strip_prefix("Modules/").unwrap_or("");
        Some(
            project
                .read_file(&provider)
                .ok()
                .map(|text| modules::parse_module_namespace(&text, name))
                .unwrap_or(fallback),
        )
    }

    fn invalidate_modules(&mut self, root: &str, path: &str) {
        let rel_path = project::rel(root, path).replace('\\', "/");
        if matches!(rel_path.as_str(), "modules_statuses.json" | "composer.json")
            || (rel_path.starts_with("Modules/")
                && rel_path.ends_with("/Providers/RouteServiceProvider.php"))
        {
            self.modules.remove(root);
        }
    }

    fn reindex_usages(&mut self, project: &Project, root: &str, path: &str) {
        if let Some(store) = self.files.get_mut(root) {
            store.update(project, root, path);
        }
    }

    fn publish_live(&mut self, doc: &Document) {
        if !doc.path.ends_with(".php") || is_blade(&doc.path) {
            return;
        }
        if self.live.get(&doc.path) == Some(&doc.version) {
            return;
        }
        let Some((_, root)) = self.laravel_project(&doc.path) else {
            return;
        };
        if !self.facts_ready(&root) {
            return;
        }
        self.live.insert(doc.path.clone(), doc.version);
        let mut items = self.inspect(&doc.path, &doc.text);
        if let Some(found) = self.analysis.get(&doc.path) {
            items.extend(found.iter().cloned());
        }
        host::publish_diagnostics(&doc.path, &items)
            .or_warn(&format!("publishing diagnostics for {}", doc.path));
    }

    fn model_table(&mut self, project: &Project, root: &str, model: &str) -> Option<String> {
        let models = self.cache.get(RefKind::Model, project, root);
        let entry = models.iter().find(|e| e.key == model)?;
        entry
            .detail
            .as_deref()?
            .strip_prefix("table ")
            .map(str::to_owned)
    }

    fn member_items(
        &mut self,
        project: &Project,
        root: &str,
        class: &str,
        text: &str,
        ctx: &members::Context,
        at: Position,
    ) -> Vec<CompletionItem> {
        let table = self.model_table(project, root, class).unwrap_or_default();
        let column_entries = self.cache.get(RefKind::Column, project, root);
        let models: Vec<(String, String)> = self
            .cache
            .get(RefKind::Model, project, root)
            .iter()
            .filter_map(|e| {
                Some((
                    e.key.clone(),
                    e.detail.as_deref()?.strip_prefix("table ")?.to_owned(),
                ))
            })
            .collect();
        let foreign: Vec<(String, String)> = column_entries
            .iter()
            .filter_map(|e| {
                let (t, c) = e.key.split_once('.')?;
                c.ends_with("_id").then(|| (t.to_owned(), c.to_owned()))
            })
            .collect();
        let prefix = format!("{class}.");
        let relations: Vec<String> = self
            .cache
            .get(RefKind::Relation, project, root)
            .iter()
            .filter_map(|e| e.key.strip_prefix(&prefix).map(str::to_owned))
            .collect();
        let framework = self.cache.framework(root);
        let model = members::Model {
            table: &table,
            columns: members::columns_of(&column_entries, &table),
            models,
            foreign,
            relations,
            casts_method: !framework.installed || framework.casts_method,
        };
        members::items(&model, ctx, at, position(text, ctx.start))
    }

    pub(crate) fn env_key_entries(&mut self, project: &Project, root: &str) -> Vec<Entry> {
        let mut entries: Vec<Entry> = self
            .cache
            .get(RefKind::Config, project, root)
            .iter()
            .filter_map(|e| {
                let key = dotenv::env_key(e.detail.as_deref()?)?;
                Some(Entry {
                    key: key.to_owned(),
                    detail: Some(e.key.clone()),
                    location: e.location.clone(),
                })
            })
            .collect();
        entries.extend(dotenv::LARAVEL_KEYS.iter().map(|(k, d)| {
            Entry::new(
                *k,
                (!d.is_empty()).then(|| (*d).to_owned()),
                "",
                Range::default(),
            )
        }));
        entries.extend(self.cache.get(RefKind::Env, project, root).iter().cloned());
        entries
    }

    pub(crate) fn env_value_entries(
        &mut self,
        project: &Project,
        root: &str,
        key: &str,
    ) -> Option<(RefKind, Vec<Entry>)> {
        let fixed = |values: &[(&str, &str)]| -> Vec<Entry> {
            values
                .iter()
                .map(|(v, d)| {
                    Entry::new(
                        *v,
                        (!d.is_empty()).then(|| (*d).to_owned()),
                        "",
                        Range::default(),
                    )
                })
                .collect()
        };
        Some(match dotenv::values_for(key)? {
            dotenv::Values::Kind(kind) => (kind, self.cache.get(kind, project, root).to_vec()),
            dotenv::Values::Static(values) => (RefKind::Rule, fixed(values)),
            dotenv::Values::Boolean => (RefKind::Rule, fixed(&[("true", ""), ("false", "")])),
            dotenv::Values::Locales => {
                let mut locales: BTreeSet<String> = self
                    .cache
                    .get(RefKind::Translation, project, root)
                    .iter()
                    .filter_map(|e| {
                        e.detail
                            .as_deref()
                            .map(|d| d.split(':').next().unwrap_or(d).trim().to_owned())
                    })
                    .collect();
                locales.extend(["en", "en_US", "pt_BR", "es", "fr", "de", "it"].map(str::to_owned));
                (
                    RefKind::Rule,
                    locales
                        .into_iter()
                        .map(|l| Entry::new(l, Some("locale".into()), "", Range::default()))
                        .collect(),
                )
            }
        })
    }

    fn env_completion(
        &mut self,
        project: &Project,
        root: &str,
        doc: &Document,
        cursor: usize,
        at: Position,
    ) -> Vec<CompletionItem> {
        match dotenv::context(&doc.text, cursor) {
            Some(dotenv::Context::Key { start, typed }) => {
                let present: BTreeSet<String> = doc
                    .text
                    .lines()
                    .filter_map(|l| {
                        let l = l.trim_start();
                        let l = l.strip_prefix("export ").unwrap_or(l);
                        l.split_once('=').map(|(k, _)| k.trim().to_owned())
                    })
                    .collect();
                let mut entries = self.env_key_entries(project, root);
                entries.retain(|e| !present.contains(&e.key));
                items(
                    RefKind::Env,
                    &entries,
                    &typed,
                    Range::new(position(&doc.text, start), at),
                )
                .into_iter()
                .map(|mut i| {
                    i.insert_text = format!("{}=", i.label);
                    i
                })
                .collect()
            }
            Some(dotenv::Context::Value { key, start, typed }) => {
                let Some((kind, entries)) = self.env_value_entries(project, root, &key) else {
                    return Vec::new();
                };
                items(
                    kind,
                    &entries,
                    &typed,
                    Range::new(position(&doc.text, start), at),
                )
            }
            None => Vec::new(),
        }
    }

    fn psr4_map(&self, project: &Project) -> Vec<(String, String)> {
        let composer = project.read_file("composer.json").unwrap_or_default();
        let mut map = casts::psr4(&composer);
        if !map.iter().any(|(ns, _)| ns == "App\\") {
            map.push(("App\\".to_owned(), "app/".to_owned()));
        }
        if composer.contains("nwidart/laravel-modules")
            && !map.iter().any(|(ns, _)| ns == "Modules\\")
        {
            map.push(("Modules\\".to_owned(), "Modules/".to_owned()));
        }
        map
    }

    fn controller_rel_path(psr4: &[(String, String)], fqn: &str) -> Option<String> {
        let clean = fqn.trim_start_matches('\\');
        psr4.iter().find_map(|(ns, dir)| {
            let rest = clean.strip_prefix(ns.as_str())?;
            Some(format!(
                "{}/{}.php",
                dir.trim_end_matches('/'),
                rest.replace('\\', "/")
            ))
        })
    }

    fn controller_class_location(
        &self,
        project: &Project,
        root: &str,
        rel_path: &str,
    ) -> Option<Location> {
        let src = project.read_file(rel_path).ok()?;
        let cls = index::parse_class(&src)?;
        let lines = Lines::new(&src);
        Some(Location {
            path: project::join(root, rel_path),
            range: lines.range(&src, cls.start, cls.end),
        })
    }

    fn inherited_controller_method(
        &self,
        project: &Project,
        root: &str,
        psr4: &[(String, String)],
        fqn: &str,
        method: &str,
    ) -> Option<Location> {
        let mut cur_fqn = fqn.trim_start_matches('\\').to_owned();
        for _ in 0..5 {
            let rel_path = Self::controller_rel_path(psr4, &cur_fqn)?;
            let src = project.read_file(&rel_path).ok()?;
            let cls = index::parse_class(&src)?;
            if let Some(m) = cls
                .methods
                .iter()
                .find(|m| m.name.eq_ignore_ascii_case(method))
            {
                let lines = Lines::new(&src);
                return Some(Location {
                    path: project::join(root, &rel_path),
                    range: lines.range(&src, m.start, m.end),
                });
            }
            let parent = cls.extends?;
            let (ns, imports) = indexer::imports(&src);
            let ns = if ns.is_empty() {
                cur_fqn
                    .rsplit_once('\\')
                    .map(|(n, _)| n.to_owned())
                    .unwrap_or_default()
            } else {
                ns
            };
            cur_fqn = indexer::resolve(&parent, &ns, &imports);
        }
        None
    }

    fn routes_in(
        &mut self,
        project: &Project,
        root: &str,
        path: &str,
        text: &str,
    ) -> Vec<index::routes::Route> {
        let own = project::rel(root, path).replace('\\', "/");
        if modules::route_file_source(&own).is_some()
            && let Some(ns) =
                modules::namespace_for_route_file(&own, self.modules_for(project, root))
        {
            return index::parse_routes_with_root(text, &ns);
        }
        index::parse_routes(text)
    }

    fn module_controller_namespace(
        &self,
        project: &Project,
        root: &str,
        own: &str,
        mod_root: &str,
        fallback: String,
    ) -> String {
        if let Some(m) = self
            .modules
            .get(root)
            .and_then(|mods| modules::module_for_controller(own, mods))
        {
            return m.namespace.clone();
        }
        let provider = format!("{mod_root}/Providers/RouteServiceProvider.php");
        let name = mod_root.strip_prefix("Modules/").unwrap_or("");
        project
            .read_file(&provider)
            .ok()
            .map(|text| modules::parse_module_namespace(&text, name))
            .unwrap_or(fallback)
    }

    fn controller_method_routes(
        &self,
        project: &Project,
        root: &str,
        path: &str,
        text: &str,
        cursor: usize,
    ) -> Vec<Location> {
        let own = project::rel(root, path).replace('\\', "/");
        let (glob, root_ns) =
            if let Some((mod_root, fallback)) = modules::controller_route_source(&own) {
                let ns = self.module_controller_namespace(project, root, &own, &mod_root, fallback);
                (format!("{mod_root}/Routes/**/*.php"), ns)
            } else if own.starts_with("app/Http/Controllers/") {
                (
                    "routes/**/*.php".to_owned(),
                    index::routes::APP_CONTROLLERS.to_owned(),
                )
            } else {
                return Vec::new();
            };
        let Some(cls) = parse_class(text) else {
            return Vec::new();
        };
        let Some(method) = cls.methods.iter().find(|m| {
            m.public
                && !m.name.starts_with("__")
                && m.start <= cursor
                && cursor <= m.start + m.name.len()
        }) else {
            return Vec::new();
        };
        let (ns, _) = indexer::imports(text);
        let fqn = if ns.is_empty() {
            cls.name.clone()
        } else {
            format!("{ns}\\{}", cls.name)
        };
        let mut out = Vec::new();
        for route_path in project::find(project, root, &glob, 500) {
            let Ok(src) = project.read_file(&route_path) else {
                continue;
            };
            let lines = Lines::new(&src);
            for route in index::parse_routes_with_root(&src, &root_ns) {
                let Some((rclass, rmethod)) = &route.action else {
                    continue;
                };
                if !rmethod.eq_ignore_ascii_case(&method.name) {
                    continue;
                }
                let class_matches = match route.class_fqn.as_deref() {
                    Some(rfqn) if rfqn.contains('\\') => {
                        rfqn.trim_start_matches('\\').eq_ignore_ascii_case(&fqn)
                    }
                    Some(rfqn) => rfqn.eq_ignore_ascii_case(&cls.name),
                    None => rclass.eq_ignore_ascii_case(&cls.name),
                };
                if !class_matches {
                    continue;
                }
                let (s, e) = route.uri.unwrap_or((route.start, route.end));
                let loc = Location {
                    path: route_path.clone(),
                    range: lines.range(&src, s, e),
                };
                if !out.contains(&loc) {
                    out.push(loc);
                }
            }
        }
        out
    }

    fn route_targets(
        &mut self,
        project: &Project,
        root: &str,
        path: &str,
        text: &str,
        cursor: usize,
    ) -> Vec<Location> {
        let controllers = self.cache.get(RefKind::Controller, project, root);
        let psr4 = self.psr4_map(project);
        let span_hits = |start: usize, end: usize| -> bool {
            let quoted = start
                .checked_sub(1)
                .and_then(|i| text.as_bytes().get(i))
                .is_some_and(|b| matches!(b, b'\'' | b'"'));
            let from = start - usize::from(quoted);
            (from..=end).contains(&cursor)
        };
        let mut out = Vec::new();
        for r in self.routes_in(project, root, path, text) {
            let on_name = (r.start..=r.end).contains(&cursor);
            let on_uri = r.uri.is_some_and(|(s, e)| (s..=e).contains(&cursor));
            let on_action = r.action_span.is_some_and(|(s, e)| span_hits(s, e));
            if !on_name && !on_uri && !on_action {
                continue;
            }
            let Some((class, method)) = r.action else {
                continue;
            };
            let class_only = on_action
                && r.action_span.is_some_and(|(s, e)| {
                    if let Some(raw) = text.get(s..e)
                        && let Some(at) = raw.find('@')
                    {
                        cursor < s + at
                    } else {
                        r.detail
                            .as_deref()
                            .is_some_and(|d| d.starts_with("resource "))
                    }
                });
            let expected_rel = r
                .class_fqn
                .as_deref()
                .and_then(|f| Self::controller_rel_path(&psr4, f));
            let fqn_suffix = r
                .class_fqn
                .as_deref()
                .map(|f| format!("/{}.php", f.trim_start_matches('\\').replace('\\', "/")));
            let path_matches = |loc_path: &str| -> bool {
                let rel_p = project::rel(root, loc_path).replace('\\', "/");
                if let Some(ref exp) = expected_rel
                    && rel_p.eq_ignore_ascii_case(exp)
                {
                    return true;
                }
                if let Some(ref suf) = fqn_suffix {
                    let lower_suf = suf.to_ascii_lowercase();
                    let lower_rel = rel_p.to_ascii_lowercase();
                    if lower_rel.ends_with(&lower_suf)
                        || format!("/{lower_rel}").ends_with(&lower_suf)
                    {
                        return true;
                    }
                }
                false
            };

            let target = if class_only {
                expected_rel
                    .as_deref()
                    .and_then(|rel_p| self.controller_class_location(project, root, rel_p))
                    .or_else(|| {
                        let key_prefix = format!("{class}.");
                        let matched = controllers
                            .iter()
                            .find(|e| {
                                e.key.starts_with(&key_prefix) && path_matches(&e.location.path)
                            })
                            .or_else(|| {
                                controllers.iter().find(|e| e.key.starts_with(&key_prefix))
                            })?;
                        let rel_p = project::rel(root, &matched.location.path).replace('\\', "/");
                        self.controller_class_location(project, root, &rel_p)
                    })
            } else {
                let key = format!("{class}.{method}");
                let has_fqn_file = expected_rel
                    .as_deref()
                    .is_some_and(|rel_p| project.read_file(rel_p).is_ok());
                controllers
                    .iter()
                    .find(|e| {
                        e.key == key && (r.class_fqn.is_none() || path_matches(&e.location.path))
                    })
                    .map(|e| e.location.clone())
                    .or_else(|| {
                        r.class_fqn.as_deref().and_then(|fqn| {
                            self.inherited_controller_method(project, root, &psr4, fqn, &method)
                        })
                    })
                    .or_else(|| {
                        (!has_fqn_file)
                            .then(|| {
                                controllers
                                    .iter()
                                    .find(|e| e.key == key)
                                    .map(|e| e.location.clone())
                            })
                            .flatten()
                    })
            };
            if let Some(loc) = target
                && !out.contains(&loc)
            {
                out.push(loc);
            }
        }
        out
    }

    fn model_of(
        &mut self,
        project: &Project,
        root: &str,
        at: (&str, usize),
        base: &eloquent::Base,
        path: &[String],
        depth: u8,
    ) -> Option<(String, bool)> {
        match self.chain_of(project, root, at, base, path, depth)? {
            (model, Shape::Model) => Some((model, false)),
            (model, Shape::Many) => Some((model, true)),
            (_, Shape::Query | Shape::Factory) => None,
        }
    }

    fn chain_of(
        &mut self,
        project: &Project,
        root: &str,
        (text, cursor): (&str, usize),
        base: &eloquent::Base,
        path: &[String],
        depth: u8,
    ) -> Option<(String, Shape)> {
        if depth > 4 {
            return None;
        }
        let model_entries = self.cache.get(RefKind::Model, project, root);
        let (mut current, mut shape) = match base {
            eloquent::Base::This => {
                let scope = scope_of(text);
                let class = scope.class?;
                (class, Shape::Model)
            }
            eloquent::Base::AuthUser => ("User".to_owned(), Shape::Model),
            eloquent::Base::Static(class) => {
                let class = if matches!(class.as_str(), "static" | "self") {
                    scope_of(text).class?
                } else {
                    class.clone()
                };
                (class, Shape::Query)
            }
            eloquent::Base::Var(var) => {
                let from_closure = eloquent::closure_param(text, cursor, var).and_then(|param| {
                    let model = self.closure_model(project, root, text, &param, depth + 1)?;
                    Some((
                        model,
                        if param.builder {
                            Shape::Query
                        } else {
                            Shape::Model
                        },
                    ))
                });
                if let Some(found) = from_closure {
                    found
                } else {
                    match eloquent::origin(text, cursor, var)? {
                        eloquent::Origin::Class { name, many } => {
                            (name, if many { Shape::Many } else { Shape::Model })
                        }
                        eloquent::Origin::Query { name } => (name, Shape::Query),
                        eloquent::Origin::Chain {
                            base,
                            path,
                            element,
                        } => {
                            let (model, inner) = self.chain_of(
                                project,
                                root,
                                (text, cursor),
                                &base,
                                &path,
                                depth + 1,
                            )?;
                            match (element, inner) {
                                (true, Shape::Many) => (model, Shape::Model),
                                (true, _) => return None,
                                (false, shape) => (model, shape),
                            }
                        }
                    }
                }
            }
        };
        let mut is_model = model_entries.iter().any(|e| e.key == short_model(&current))
            || self.model_source(project, root, text, &current).is_some();
        if !is_model && path.is_empty() {
            return None;
        }
        let mut cur_fqn = if !is_model {
            container::resolve_class_fqn(text, &current)?
        } else {
            String::new()
        };
        let scopes = self.cache.get(RefKind::Scope, project, root);
        for step in path {
            if !is_model {
                let own_fqn = scope_of(text)
                    .class
                    .and_then(|c| container::resolve_class_fqn(text, &c));
                let seed = (own_fqn.as_deref() == Some(cur_fqn.as_str())).then_some(text);
                let (next_fqn, many) = if let Some(call) = step.strip_suffix("()") {
                    container::resolve_method_return_type(project, &cur_fqn, call)?
                } else {
                    (
                        container::resolve_property_type_seeded(project, &cur_fqn, step, seed)?,
                        false,
                    )
                };
                if model_entries
                    .iter()
                    .any(|e| e.key == short_model(&next_fqn))
                    || self.model_source(project, root, text, &next_fqn).is_some()
                {
                    current = next_fqn;
                    shape = if many { Shape::Many } else { Shape::Model };
                    is_model = true;
                } else {
                    cur_fqn = next_fqn;
                }
                continue;
            }
            if let Some(call) = step.strip_suffix("()") {
                let relation = (shape == Shape::Model)
                    .then(|| {
                        self.resolve_relation_step(project, root, text, &current, call)
                            .map(|(target, _)| target)
                    })
                    .flatten();
                if let Some(target) = relation {
                    current = target;
                    shape = Shape::Query;
                    continue;
                }
                if shape != Shape::Many
                    && scopes
                        .iter()
                        .any(|e| e.key == format!("{}.{call}", short_model(&current)))
                {
                    shape = Shape::Query;
                    continue;
                }
                shape = relations::after_call(shape, call)?;
                continue;
            }
            if shape != Shape::Model {
                return None;
            }
            let (target, kind) = self.resolve_relation_step(project, root, text, &current, step)?;
            shape = if eloquent::is_many(&kind) {
                Shape::Many
            } else {
                Shape::Model
            };
            current = target;
        }
        is_model.then_some((current, shape))
    }

    fn enclosing_model(&mut self, project: &Project, text: &str) -> Option<String> {
        let scope = scope_of(text);
        let class = scope.class?;
        if scope.model || container::resolve_project_model(project, text, &class).is_some() {
            Some(class)
        } else {
            None
        }
    }

    fn head_model(
        &mut self,
        project: &Project,
        root: &str,
        (text, cursor): (&str, usize),
        head: &str,
        steps: &[String],
        depth: u8,
    ) -> Option<String> {
        if depth > 4 {
            return None;
        }
        let mut current = match head.strip_prefix('$') {
            Some("this") => {
                if let Some(m) = self.enclosing_model(project, text) {
                    m
                } else if !steps.is_empty() {
                    scope_of(text).class?
                } else {
                    return None;
                }
            }
            Some(var) => {
                if let Some((m, _)) = self.chain_of(
                    project,
                    root,
                    (text, cursor),
                    &eloquent::Base::Var(var.to_owned()),
                    &[],
                    depth + 1,
                ) {
                    m
                } else if !steps.is_empty() {
                    match eloquent::origin(text, cursor, var)? {
                        eloquent::Origin::Class { name, .. } | eloquent::Origin::Query { name } => {
                            name
                        }
                        eloquent::Origin::Chain { .. } => return None,
                    }
                } else {
                    return None;
                }
            }
            None if matches!(head, "self" | "static") => self.enclosing_model(project, text)?,
            None => head.to_owned(),
        };
        let is_model_name = |this: &mut Self, name: &str| {
            this.cache
                .get(RefKind::Model, project, root)
                .iter()
                .any(|e| e.key == short_model(name))
                || this.model_source(project, root, text, name).is_some()
        };
        let mut is_model = is_model_name(self, &current);
        let mut cur_fqn = if !is_model {
            if steps.is_empty() {
                return None;
            }
            container::resolve_class_fqn(text, &current)?
        } else {
            String::new()
        };
        for step in steps {
            if !is_model {
                let own_fqn = scope_of(text)
                    .class
                    .and_then(|c| container::resolve_class_fqn(text, &c));
                let seed = (own_fqn.as_deref() == Some(cur_fqn.as_str())).then_some(text);
                let next_fqn = container::resolve_method_return_type(project, &cur_fqn, step)
                    .map(|(f, _)| f)
                    .or_else(|| {
                        container::resolve_property_type_seeded(project, &cur_fqn, step, seed)
                    })?;
                if is_model_name(self, &next_fqn) {
                    current = next_fqn;
                    is_model = true;
                } else {
                    cur_fqn = next_fqn;
                }
                continue;
            }
            if let Some((target, _)) =
                self.resolve_relation_step(project, root, text, &current, step)
            {
                current = target;
            }
        }
        is_model.then_some(current)
    }

    fn closure_model(
        &mut self,
        project: &Project,
        root: &str,
        text: &str,
        param: &eloquent::ClosureParam,
        depth: u8,
    ) -> Option<String> {
        let mut model = self.head_model(
            project,
            root,
            (text, param.at),
            &param.head,
            &param.steps,
            depth,
        )?;
        if let Some(related) = &param.related {
            for step in related.split('.') {
                let (target, _) = self.resolve_relation_step(project, root, text, &model, step)?;
                model = target;
            }
        }
        Some(model)
    }

    fn infer_head(&mut self, project: &Project, root: &str, text: &str, arg: &mut php::StringArg) {
        let tokens = php::tokenize(text, 0, (arg.call_start + 1).min(text.len()));
        let Some(open) = tokens
            .iter()
            .rposition(|t| t.start == arg.call_start && t.kind == php::Kind::Open('('))
        else {
            return;
        };
        let Some((head, steps)) = php::chain(&tokens, open) else {
            return;
        };
        if !head.starts_with('$') && steps.is_empty() && !matches!(head.as_str(), "self" | "static")
        {
            return;
        }
        if let Some(model) =
            self.head_model(project, root, (text, arg.call_start), &head, &steps, 0)
        {
            arg.head = Some(model);
        } else if let Some((table, _)) = eloquent::db_table_context(text, arg.call_start) {
            arg.head = Some(format!("@table:{table}"));
        }
    }

    fn model_source(
        &mut self,
        project: &Project,
        root: &str,
        caller_text: &str,
        model: &str,
    ) -> Option<(String, String, String)> {
        if model.contains('\\') {
            let clean = model.trim_start_matches('\\').to_owned();
            let (rel_path, src) = container::file_for_fqn(project, &clean)?;
            if !container::is_eloquent_class(project, &clean, &src) {
                return None;
            }
            return Some((clean, project::join(root, &rel_path), src));
        }
        if let Some(path) = self
            .cache
            .get(RefKind::Model, project, root)
            .iter()
            .find(|e| e.key == model)
            .map(|e| e.location.path.clone())
            && let Some(src) = self
                .cache
                .model_source(root, &path)
                .or_else(|| crate::project::read_listed(project, &path).ok())
        {
            let (ns, _) = indexer::imports(&src);
            let fqn = if ns.is_empty() {
                model.to_owned()
            } else {
                format!("{ns}\\{model}")
            };
            return Some((fqn, path, src));
        }
        let (fqn, rel_path, src) = container::resolve_project_model(project, caller_text, model)?;
        Some((fqn, project::join(root, &rel_path), src))
    }

    fn model_table_in(
        &mut self,
        project: &Project,
        root: &str,
        caller_text: &str,
        model: &str,
    ) -> Option<String> {
        if !model.contains('\\')
            && let Some(table) = self.model_table(project, root, model)
        {
            return Some(table);
        }
        let (_, _, src) = self.model_source(project, root, caller_text, model)?;
        let class = parse_class(&src)?;
        Some(index::table_for(&class))
    }

    fn resolve_relation_step(
        &mut self,
        project: &Project,
        root: &str,
        caller_text: &str,
        model: &str,
        step: &str,
    ) -> Option<(String, String)> {
        if !model.contains('\\') {
            let cached = self
                .cache
                .get(RefKind::Relation, project, root)
                .iter()
                .find(|e| e.key == format!("{model}.{step}"))
                .cloned();
            if let Some(entry) = cached
                && let Some(detail) = entry.detail.as_deref()
            {
                let kind = detail.split('(').next().unwrap_or(detail).to_owned();
                if let Some(target) = relation_target(Some(detail)) {
                    let in_cache = self
                        .cache
                        .get(RefKind::Model, project, root)
                        .iter()
                        .any(|e| e.key == target);
                    if in_cache {
                        return Some((target, kind));
                    }
                    if let Ok(src) = crate::project::read_listed(project, &entry.location.path)
                        && let Some((owner_fqn, _, _)) =
                            self.model_source(project, root, caller_text, model)
                        && let Some(target_fqn) =
                            container::relation_target_fqn(&src, &owner_fqn, step)
                    {
                        return Some((target_fqn, kind));
                    }
                    return Some((target, kind));
                }
            }
        }
        let (fqn, _, _) = self.model_source(project, root, caller_text, model)?;
        let (_, kind, target, _) = container::collect_model_relations(project, root, &fqn)
            .into_iter()
            .find(|(name, _, _, _)| name.eq_ignore_ascii_case(step))?;
        Some((target?, kind))
    }

    fn model_text(&mut self, project: &Project, root: &str, model: &str) -> Option<String> {
        let path = self
            .cache
            .get(RefKind::Model, project, root)
            .iter()
            .find(|e| e.key == model)?
            .location
            .path
            .clone();
        self.cache
            .model_source(root, &path)
            .or_else(|| crate::project::read_listed(project, &path).ok())
    }

    fn eloquent_members(
        &mut self,
        project: &Project,
        root: &str,
        doc: &Document,
        cursor: usize,
        at: Position,
    ) -> Option<Vec<CompletionItem>> {
        let access = eloquent::access_at(&doc.text, cursor, false)?;
        let typed = &doc.text[access.start..cursor];
        let replace = Range::new(position(&doc.text, access.start), at);
        if let Some((last, parents)) = access.path.split_last()
            && let Some(name) = last.strip_suffix("()")
            && let Some((parent, false)) =
                self.model_of(project, root, (&doc.text, cursor), &access.base, parents, 0)
            && let Some(detail) = self
                .cache
                .get(RefKind::Relation, project, root)
                .iter()
                .find(|e| e.key == format!("{parent}.{name}"))
                .and_then(|e| e.detail.clone())
            && let Some(target) = relation_target(Some(&detail))
        {
            let kind = detail.split('(').next().unwrap_or(&detail);
            let framework = self.cache.framework(root);
            return Some(relations::method_items(
                &relations::relation_methods(kind, &framework),
                &target,
                typed,
                replace,
            ));
        }
        if let Some((column, parents)) = access.path.split_last()
            && !column.ends_with("()")
            && let Some((model, false)) =
                self.model_of(project, root, (&doc.text, cursor), &access.base, parents, 0)
            && let Some(model_text) = self.model_text(project, root, &model)
            && let Some((path, text)) = casts::target_file(project, &model_text, column)
            && let Some(members) = objects::with_traits(project, (&path, &text), 0)
        {
            return Some(object_items(&members, typed, replace));
        }
        let (model, shape) = match self.chain_of(
            project,
            root,
            (&doc.text, cursor),
            &access.base,
            &access.path,
            0,
        ) {
            Some(found) => found,
            None => {
                if access.path.is_empty()
                    && let eloquent::Base::Var(var) = &access.base
                    && let Some(eloquent::Origin::Class { name, many: false }) =
                        eloquent::origin(&doc.text, cursor, var)
                    && let Some(fields) =
                        container::form_request_fields(project, root, &doc.text, &name)
                {
                    return Some(items(RefKind::Column, &fields, typed, replace));
                }
                return None;
            }
        };
        match shape {
            Shape::Many => {
                let framework = self.cache.framework(root);
                return Some(relations::method_items(
                    &relations::collection_methods(&framework),
                    &model,
                    typed,
                    replace,
                ));
            }
            Shape::Query => {
                let prefix = format!("{model}.");
                let scopes: Vec<(String, &str)> = self
                    .cache
                    .get(RefKind::Scope, project, root)
                    .iter()
                    .filter_map(|e| e.key.strip_prefix(&prefix))
                    .map(|name| (name.to_owned(), "scope: Builder<{T}>"))
                    .collect();
                let mut out = relations::method_items(&scopes, &model, typed, replace);
                for item in &mut out {
                    item.sort_text = item.sort_text.take().map(|s| format!("!{s}"));
                }
                let framework = self.cache.framework(root);
                out.extend(relations::method_items(
                    &relations::query_methods(&framework),
                    &model,
                    typed,
                    replace,
                ));
                if access.path.is_empty()
                    && matches!(access.base, eloquent::Base::Static(_))
                    && let Some(model_text) = self.model_text(project, root, &model)
                    && factories::file(project, &model, &model_text).is_some()
                {
                    let factory = [("factory", "($count = null, $state = []): Factory<{T}>")];
                    out.extend(relations::method_items(&factory, &model, typed, replace));
                }
                return Some(out);
            }
            Shape::Factory => {
                let framework = self.cache.framework(root);
                let model_text = self.model_text(project, root, &model).unwrap_or_default();
                let states = factories::file(project, &model, &model_text)
                    .map(|(_, text)| factories::states(&text))
                    .unwrap_or_default();
                let mut out = relations::method_items(&states, &model, typed, replace);
                for item in &mut out {
                    item.sort_text = item.sort_text.take().map(|s| format!("!{s}"));
                }
                out.extend(relations::method_items(
                    &relations::factory_methods(&framework),
                    &model,
                    typed,
                    replace,
                ));
                return Some(out);
            }
            Shape::Model => {}
        }
        let mut out = Vec::new();
        let mut seen_fields = BTreeSet::new();
        let mut seen_relations = BTreeSet::new();
        let lower_typed = typed.to_lowercase();
        let model_source = self.model_source(project, root, &doc.text, &model);
        let model_text = model_source
            .as_ref()
            .map(|(_, _, src)| src.as_str())
            .unwrap_or("");
        if let Some(table) = self.model_table(project, root, &model) {
            let model_casts: BTreeSet<String> = modeldoc::casts(model_text)
                .into_iter()
                .map(|(c, _)| c)
                .collect();
            let columns: Vec<Entry> = self
                .prefixed(RefKind::Column, project, root, &table)
                .into_iter()
                .map(|e| {
                    seen_fields.insert(e.key.to_ascii_lowercase());
                    let cast = model_casts
                        .contains(&e.key)
                        .then(|| casts::resolve(project, root, model_text, &e.key))
                        .flatten();
                    match (cast, e.detail.as_deref()) {
                        (Some(c), Some(d)) => Entry {
                            detail: Some(format!("{d} → {}", c.label)),
                            ..e
                        },
                        (Some(c), None) => Entry {
                            detail: Some(c.label),
                            ..e
                        },
                        (None, _) => e,
                    }
                })
                .collect();
            out.extend(items(RefKind::Column, &columns, typed, replace));
        }
        let relations: Vec<Entry> = self
            .prefixed(RefKind::Relation, project, root, &model)
            .into_iter()
            .map(|e| {
                seen_relations.insert(e.key.to_ascii_lowercase());
                let detail = e.detail.as_deref().map(|d| {
                    let kind = d.split('(').next().unwrap_or(d);
                    match relation_target(Some(d)) {
                        Some(target) => format!("{kind} → {target}"),
                        None => kind.to_owned(),
                    }
                });
                Entry { detail, ..e }
            })
            .collect();
        out.extend(
            items(RefKind::Model, &relations, typed, replace)
                .into_iter()
                .map(|mut i| {
                    i.sort_text = i.sort_text.map(|s| format!("~{s}"));
                    i
                }),
        );
        if let Some((fqn, path, src)) = model_source {
            let mut push_field = |name: &str, detail: String, rank: &str| {
                let lower = name.to_ascii_lowercase();
                if seen_fields.contains(&lower) || seen_relations.contains(&lower) {
                    return;
                }
                seen_fields.insert(lower.clone());
                if lower.contains(&lower_typed) {
                    out.push(CompletionItem {
                        detail: Some(detail),
                        replace: Some(replace),
                        sort_text: Some(format!("{rank}{name}")),
                        ..CompletionItem::new(
                            name,
                            openidea_plugin::providers::CompletionKind::Field,
                        )
                    });
                }
            };
            if access.path.is_empty()
                && let eloquent::Base::Var(var) = &access.base
            {
                for (attr, rel) in eloquent::query_aggregates(&doc.text, cursor, var) {
                    push_field(&attr, format!("aggregate · {rel}"), "0");
                }
            }
            for (name, ty, _) in eloquent::phpdoc_properties(&src) {
                push_field(&name, format!("{ty} · @property"), "1");
            }
            for (name, _) in eloquent::fillable_fields(&src) {
                push_field(&name, format!("fillable · {model}"), "1");
            }
            for entry in
                container::collect_model_accessors(project, root, &fqn, Some((&path, &src)))
            {
                push_field(
                    &entry.key,
                    entry.detail.unwrap_or_else(|| "accessor".to_owned()),
                    "1",
                );
            }
            for entry in
                self.ide_helper_entries(project, root, &fqn, short_model(&model), &seen_relations)
            {
                push_field(
                    &entry.key,
                    entry
                        .detail
                        .unwrap_or_else(|| "_ide_helper_models".to_owned()),
                    "1",
                );
            }
            if let Some(members) = container::collect_members(project, &fqn, true) {
                for (name, ty) in &members.properties {
                    let detail = if ty.is_empty() {
                        model.clone()
                    } else {
                        ty.clone()
                    };
                    push_field(name, detail, "1");
                }
                let methods: Vec<(&str, &str)> = members
                    .methods
                    .iter()
                    .filter(|(name, _, is_static)| {
                        if *is_static {
                            return false;
                        }
                        let lower = name.to_ascii_lowercase();
                        if seen_relations.contains(&lower) {
                            return false;
                        }
                        !name
                            .strip_prefix("scope")
                            .is_some_and(|rest| rest.chars().next().is_some_and(char::is_uppercase))
                    })
                    .map(|(n, s, _)| (n.as_str(), s.as_str()))
                    .collect();
                let mut calls = relations::method_items(&methods, &model, typed, replace);
                for item in &mut calls {
                    item.sort_text = item.sort_text.take().map(|s| format!("2{s}"));
                }
                out.extend(calls);
            }
        }
        Some(out)
    }

    fn model_fqn(&mut self, project: &Project, root: &str, model: &str) -> Option<String> {
        let path = self
            .cache
            .get(RefKind::Model, project, root)
            .iter()
            .find(|e| e.key == model)?
            .location
            .path
            .clone();
        let composer = project.read_file("composer.json").unwrap_or_default();
        let namespace = namespaces::for_path(project::rel(root, &path), &casts::psr4(&composer))
            .into_iter()
            .next()?;
        Some(format!("{namespace}\\{model}"))
    }

    fn static_candidates(&mut self, project: &Project, root: &str) -> Vec<statics::Candidate> {
        let framework = self.cache.framework(root);
        let mut facades = framework.facades.clone();
        if facades.is_empty() {
            facades =
                statics::config_aliases(&project.read_file("config/app.php").unwrap_or_default());
        }
        let symbols = self.project_symbols(root);
        let mut out: Vec<statics::Candidate> = symbols
            .iter()
            .filter(|s| s.statically || s.cast)
            .map(|s| statics::Candidate {
                fqn: s.fqn.clone(),
                detail: match s.keyword.as_str() {
                    "enum" => "enum".to_owned(),
                    _ if s.statically => "static class".to_owned(),
                    _ => "cast".to_owned(),
                },
                cast: s.cast,
                statically: s.statically,
            })
            .collect();
        out.extend(facades.into_iter().map(|(alias, fqn)| statics::Candidate {
            detail: if fqn.contains("\\Facades\\") {
                "Laravel facade".to_owned()
            } else {
                format!("Laravel {alias}")
            },
            fqn,
            cast: false,
            statically: true,
        }));
        out
    }

    fn model_of_file(&mut self, project: &Project, root: &str, path: &str) -> Option<String> {
        self.cache
            .get(RefKind::Model, project, root)
            .iter()
            .find(|e| project::same_path(&e.location.path, path))
            .map(|e| e.key.clone())
    }

    fn declaration_usages(
        &mut self,
        project: &Project,
        root: &str,
        doc: &Document,
        cursor: usize,
    ) -> Option<Vec<Location>> {
        let own = project::rel(root, &doc.path).replace('\\', "/");
        if !(own.starts_with("app/") || own.starts_with("database/")) || is_blade(&doc.path) {
            return None;
        }
        let text = &doc.text;
        let (start, end) = eloquent::word_span(text, cursor)?;
        let before = text[..start].trim_end();
        let keyword = before
            .rsplit(|c: char| !c.is_ascii_alphabetic())
            .next()
            .unwrap_or_default();
        if !matches!(keyword, "class" | "enum" | "interface" | "trait") {
            return None;
        }
        let name = &text[start..end];
        if !self.usages_ready(root) {
            return None;
        }
        let files = self.store(root).files_using(name, &own);
        let mut out = Vec::new();
        for (path, _) in files.into_iter().take(USAGE_FILES) {
            let full = project::join(root, &path);
            let Ok(source) = project.read_file(&full) else {
                continue;
            };
            let cleaned = usages::clean(&source, path.ends_with(".blade.php"));
            let lines = Lines::new(&source);
            for at in usages::occurrences(&cleaned, name) {
                out.push(Location {
                    path: full.clone(),
                    range: lines.range(&source, at, at + name.len()),
                });
            }
        }
        (!out.is_empty()).then_some(out)
    }

    fn config_key_usages(
        &mut self,
        project: &Project,
        root: &str,
        doc: &Document,
        cursor: usize,
    ) -> Option<Vec<Location>> {
        if is_blade(&doc.path) {
            return None;
        }
        let own = project::rel(root, &doc.path).replace('\\', "/");
        let prefixes = modules::config_prefixes(project, &own);
        if prefixes.is_empty() {
            return None;
        }
        let bytes = doc.text.as_bytes();
        let keys = php::array_keys(&php::tokenize(&doc.text, 0, doc.text.len()));
        let key = keys.into_iter().find(|k| {
            let quoted = k
                .start
                .checked_sub(1)
                .and_then(|i| bytes.get(i))
                .is_some_and(|b| matches!(b, b'\'' | b'"'));
            let from = k.start - usize::from(quoted);
            from <= cursor && cursor <= k.end
        })?;
        let module = modules::module_of_rel(&own);
        if let Some(module) = module {
            self.store(root)
                .ensure_module_config_usages(project, root, module);
        }
        if !self.usages_ready(root) {
            self.read_project(project, root, std::time::Duration::from_millis(40));
        }
        if module.is_none() {
            let top = prefixes[0]
                .rsplit('.')
                .next()
                .unwrap_or(prefixes[0].as_str());
            self.store(root)
                .ensure_vendor_config_usages(project, root, top);
        }
        let self_usages = projectfiles::extract_config_usages(&own, &doc.text);
        let mut found = Vec::new();
        for file in &prefixes {
            let full_key = format!("{file}.{}", key.path);
            found.extend(self.store(root).config_usages(root, &full_key, &own));
            let prefix = format!("{full_key}.");
            for (used, range) in &self_usages {
                if used == &full_key || used.starts_with(&prefix) {
                    found.push(Location {
                        path: doc.path.clone(),
                        range: *range,
                    });
                }
            }
        }
        found.sort_by(|a, b| {
            (
                &a.path,
                a.range.start.line,
                a.range.start.character,
                a.range.end.line,
                a.range.end.character,
            )
                .cmp(&(
                    &b.path,
                    b.range.start.line,
                    b.range.start.character,
                    b.range.end.line,
                    b.range.end.character,
                ))
        });
        found.dedup();
        (!found.is_empty()).then_some(found)
    }

    fn relation_snippets(
        &mut self,
        project: &Project,
        root: &str,
        class: &str,
        text: &str,
        cursor: usize,
        at: Position,
    ) -> Vec<CompletionItem> {
        let Some(start) = snippets::word_at(text, cursor) else {
            return Vec::new();
        };
        let table = self.model_table(project, root, class).unwrap_or_default();
        let mut tables: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for e in self.cache.get(RefKind::Column, project, root).iter() {
            if let Some((t, c)) = e.key.split_once('.') {
                tables.entry(t.to_owned()).or_default().push(c.to_owned());
            }
        }
        let composer = project.read_file("composer.json").unwrap_or_default();
        let map = casts::psr4(&composer);
        let mut models: Vec<(String, String)> = Vec::new();
        let mut fqns: BTreeMap<String, String> = BTreeMap::new();
        for e in self.cache.get(RefKind::Model, project, root).iter() {
            if let Some(t) = e.detail.as_deref().and_then(|d| d.strip_prefix("table ")) {
                models.push((e.key.clone(), t.to_owned()));
            }
            if let Some(ns) = namespaces::for_path(project::rel(root, &e.location.path), &map)
                .into_iter()
                .next()
            {
                fqns.insert(e.key.clone(), format!("{ns}\\{}", e.key));
            }
        }
        let prefix = format!("{class}.");
        let existing: Vec<String> = self
            .cache
            .get(RefKind::Relation, project, root)
            .iter()
            .filter_map(|e| e.key.strip_prefix(&prefix).map(str::to_owned))
            .collect();
        let namespace = text
            .lines()
            .find_map(|l| l.trim().strip_prefix("namespace "))
            .map(|n| n.trim_end_matches(';').trim().to_owned());
        let import = |model: &str| {
            fqns.get(model)
                .filter(|fqn| fqn.rsplit_once('\\').map(|(ns, _)| ns) != namespace.as_deref())
                .cloned()
        };
        relsnips::items(
            &relsnips::Facts {
                model: class,
                table: &table,
                tables: &tables,
                models: &models,
                existing: &existing,
            },
            &relsnips::Context {
                typed: &text[start..cursor],
                replace: Range::new(position(text, start), at),
                text,
                import: &import,
            },
        )
    }

    fn closure_items(
        &mut self,
        project: &Project,
        root: &str,
        doc: &Document,
        cursor: usize,
        at: Position,
    ) -> Option<Vec<CompletionItem>> {
        let site = closures::site(&doc.text, cursor)?;
        let found = match &site.callee {
            closures::Callee::Member { name_end, .. } => {
                eloquent::access_at(&doc.text, *name_end, false).and_then(|access| {
                    self.chain_of(
                        project,
                        root,
                        (&doc.text, cursor),
                        &access.base,
                        &access.path,
                        0,
                    )
                    .map(|(m, s)| (m, s, false))
                })
            }
            closures::Callee::Static { class, .. } => {
                let short = class.rsplit('\\').next().unwrap_or(class).to_owned();
                let base = eloquent::Base::Static(short);
                self.chain_of(project, root, (&doc.text, cursor), &base, &[], 0)
                    .map(|(m, s)| (m, s, true))
            }
            closures::Callee::Function { .. } => None,
        };
        let fqn = found
            .as_ref()
            .and_then(|(model, _, _)| self.model_fqn(project, root, model));
        let receiver = found
            .as_ref()
            .map(|(model, shape, is_static)| closures::Receiver {
                model,
                model_fqn: fqn.as_deref(),
                shape: *shape,
                is_static: *is_static,
            });
        let user_fqn = self.model_fqn(project, root, "User");
        let user = user_fqn.as_deref().map(|fqn| ("User", fqn));
        let params = closures::params(&site, receiver.as_ref(), user)?;
        let namespace = doc
            .text
            .lines()
            .find_map(|l| l.trim().strip_prefix("namespace "))
            .map(|n| n.trim_end_matches(';').trim().to_owned());
        let imports: Vec<&str> = params
            .iter()
            .filter_map(|p| p.fqn.as_deref())
            .filter(|fqn| fqn.rsplit_once('\\').map(|(ns, _)| ns) != namespace.as_deref())
            .collect();
        let edits = snippets::import_edits(&doc.text, &imports);
        let (shown, escaped) = closures::signature(&params);
        let replace = Range::new(position(&doc.text, site.start), at);
        let item = |label: String, insert: String, filter: &str, rank: &str| CompletionItem {
            detail: Some("typed closure".into()),
            insert_text: insert,
            snippet: true,
            replace: Some(replace),
            sort_text: Some(format!("!{rank}")),
            filter_text: Some(filter.to_owned()),
            additional_edits: edits.clone(),
            ..CompletionItem::new(&label, openidea_plugin::providers::CompletionKind::Snippet)
        };
        Some(vec![
            item(
                format!("fn ({shown}) =>"),
                format!("fn ({escaped}) => $0"),
                "fn",
                "0",
            ),
            item(
                format!("function ({shown})"),
                format!("function ({escaped}) {{\n\t$0\n}}"),
                "function",
                "1",
            ),
        ])
    }

    fn factory_definition(
        &mut self,
        project: &Project,
        root: &str,
        doc: &Document,
        cursor: usize,
    ) -> Option<Vec<Location>> {
        let text = &doc.text;
        let (start, end) = eloquent::word_span(text, cursor)?;
        if &text[start..end] == "HasFactory" {
            return self.has_factory_definition(project, root, text);
        }
        if &text[start..end] != "factory" || !text[end..].trim_start().starts_with('(') {
            return None;
        }
        let class_end = text[..start].trim_end().strip_suffix("::")?;
        let class_start = class_end
            .rfind(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '\\'))
            .map_or(0, |i| i + 1);
        let class = class_end[class_start..].trim_start_matches('\\');
        let model = class.rsplit('\\').next().unwrap_or(class);
        let model = if matches!(model, "static" | "self") {
            scope_of(text).class?
        } else {
            model.to_owned()
        };
        let model_text = self.model_text(project, root, &model)?;
        if let Some((path, factory)) = factories::file(project, &model, &model_text) {
            let at = factories::class_offset(&factory);
            let lines = Lines::new(&factory);
            return Some(vec![Location {
                path: project::join(root, &path),
                range: lines.range(&factory, at, at),
            }]);
        }
        self.cache.load_framework(project, root);
        let framework = self.cache.framework(root);
        Some(framework.factory_method.clone().into_iter().collect())
    }

    fn has_factory_definition(
        &mut self,
        project: &Project,
        root: &str,
        text: &str,
    ) -> Option<Vec<Location>> {
        let model = scope_of(text).class?;
        let model_text = self.model_text(project, root, &model)?;
        if let Some((path, factory)) = factories::file(project, &model, &model_text) {
            let at = factories::class_offset(&factory);
            return Some(vec![Location {
                path: project::join(root, &path),
                range: Lines::new(&factory).range(&factory, at, at),
            }]);
        }
        self.cache.load_framework(project, root);
        let method = self.cache.framework(root).factory_method.clone()?;
        let trait_file = project
            .read_file(project::rel(root, &method.path))
            .ok()
            .and_then(|source| {
                let at = modelmap::first_offset(&source, "trait HasFactory")?;
                let at = at + "trait ".len();
                Some(Location {
                    path: method.path.clone(),
                    range: Lines::new(&source).range(&source, at, at + "HasFactory".len()),
                })
            });
        Some(vec![trait_file.unwrap_or(method)])
    }

    fn scope_call_definition(
        &mut self,
        project: &Project,
        root: &str,
        doc: &Document,
        cursor: usize,
    ) -> Option<Vec<Location>> {
        let text = &doc.text;
        let (start, end) = eloquent::word_span(text, cursor)?;
        if !text[end..].trim_start().starts_with('(') {
            return None;
        }
        let name = &text[start..end];
        let before = text[..start].trim_end();
        let model = if let Some(class_end) = before.strip_suffix("::") {
            let class = &class_end[eloquent::word_span(class_end, class_end.len())?.0..];
            Some(class.rsplit('\\').next().unwrap_or(class).to_owned())
        } else if before.ends_with("->") {
            eloquent::access_at(text, cursor, true).and_then(|a| {
                self.model_of(project, root, (text, cursor), &a.base, &a.path, 0)
                    .map(|(m, _)| m)
            })
        } else {
            return None;
        };
        let scopes = self.cache.get(RefKind::Scope, project, root);
        let of_model: Vec<Location> = model
            .iter()
            .flat_map(|m| {
                scopes
                    .iter()
                    .filter(move |e| e.key == format!("{m}.{name}"))
            })
            .map(|e| e.location.clone())
            .collect();
        let found = if of_model.is_empty() {
            scopes
                .iter()
                .filter(|e| e.key.rsplit('.').next() == Some(name))
                .map(|e| e.location.clone())
                .collect()
        } else {
            of_model
        };
        (!found.is_empty()).then_some(found)
    }

    fn eloquent_definition(
        &mut self,
        project: &Project,
        root: &str,
        doc: &Document,
        cursor: usize,
    ) -> Option<Vec<Location>> {
        let access = eloquent::access_at(&doc.text, cursor, true)?;
        let word = doc.text[access.start..access.end].to_owned();
        let (model, many) = match self.model_of(
            project,
            root,
            (&doc.text, cursor),
            &access.base,
            &access.path,
            0,
        ) {
            Some(found) => found,
            None => {
                if access.path.is_empty()
                    && let eloquent::Base::Var(var) = &access.base
                    && let Some(eloquent::Origin::Class { name, many: false }) =
                        eloquent::origin(&doc.text, cursor, var)
                    && let Some(fields) =
                        container::form_request_fields(project, root, &doc.text, &name)
                    && let Some(entry) = fields.into_iter().find(|e| e.key == word)
                {
                    return Some(vec![entry.location]);
                }
                return None;
            }
        };
        if many {
            return None;
        }
        if access.path.is_empty()
            && let eloquent::Base::Var(var) = &access.base
            && let Some((_, rel)) = eloquent::query_aggregates(&doc.text, cursor, var)
                .into_iter()
                .find(|(attr, _)| attr == &word)
            && let Some((fqn, _, _)) = self.model_source(project, root, &doc.text, &model)
            && let Some((_, _, _, loc)) = container::collect_model_relations(project, root, &fqn)
                .into_iter()
                .find(|(name, _, _, _)| name.eq_ignore_ascii_case(&rel))
        {
            return Some(vec![loc]);
        }
        let relation = self
            .cache
            .get(RefKind::Relation, project, root)
            .iter()
            .find(|e| e.key == format!("{model}.{word}"))
            .cloned();
        if let Some(relation) = relation {
            let target = relation_target(relation.detail.as_deref())?;
            let found: Vec<Location> = self
                .cache
                .get(RefKind::Model, project, root)
                .iter()
                .filter(|e| e.key == target)
                .map(|e| e.location.clone())
                .collect();
            return Some(if found.is_empty() {
                vec![relation.location]
            } else {
                found
            });
        }
        if let Some(text) = self.model_text(project, root, &model)
            && let Some(location) =
                casts::resolve(project, root, &text, &word).and_then(|t| t.location)
        {
            return Some(vec![location]);
        }
        let model_src = self.model_source(project, root, &doc.text, &model);
        if let Some((fqn, _, _)) = &model_src
            && let Some(entry) = self
                .ide_helper_entries(project, root, fqn, short_model(&model), &BTreeSet::new())
                .into_iter()
                .find(|e| e.key == word)
        {
            return Some(vec![entry.location]);
        }
        if let Some(table) = self.model_table(project, root, &model) {
            let column = format!("{table}.{word}");
            let found: Vec<Location> = self
                .cache
                .get(RefKind::Column, project, root)
                .iter()
                .filter(|e| e.key == column && !e.location.path.is_empty())
                .map(|e| e.location.clone())
                .collect();
            if !found.is_empty() {
                return Some(found);
            }
        }
        if let Some((fqn, _, _)) = model_src
            && let Some(loc) = container::find_member_in_fqn(project, root, &fqn, &word, true)
        {
            return Some(vec![loc]);
        }
        None
    }

    fn walk_relations(
        &mut self,
        project: &Project,
        root: &str,
        caller_text: &str,
        model: &str,
        path: &[String],
    ) -> Option<String> {
        let mut current = model.to_owned();
        for step in path {
            let (target, _) =
                self.resolve_relation_step(project, root, caller_text, &current, step)?;
            current = target;
        }
        Some(current)
    }

    fn model_for_table(&mut self, project: &Project, root: &str, table: &str) -> Option<String> {
        let want = format!("table {table}");
        self.cache
            .get(RefKind::Model, project, root)
            .iter()
            .find(|e| e.detail.as_deref() == Some(want.as_str()))
            .map(|e| e.key.clone())
    }

    fn resolve_table_alias(text: &str, call_start: usize, want: &mut Want) {
        if let Want::Columns {
            model: None,
            table: Some(t),
        } = want
            && let Some((_, aliases)) = eloquent::db_table_context(text, call_start)
            && let Some(real) = aliases.get(t.as_str())
        {
            *t = real.clone();
        }
    }

    fn columns_for_model(
        &mut self,
        project: &Project,
        root: &str,
        caller_text: &str,
        model: Option<&str>,
        table: Option<&str>,
    ) -> Vec<Entry> {
        let owned_model = model
            .map(str::to_owned)
            .or_else(|| table.and_then(|t| self.model_for_table(project, root, t)));
        let model = owned_model.as_deref();
        let model_table = model.and_then(|m| self.model_table_in(project, root, caller_text, m));
        let resolved_table = table.map(str::to_owned).or_else(|| model_table.clone());
        let mut entries = Vec::new();
        let mut seen = BTreeSet::new();
        let model_ctx = model
            .filter(|_| table.is_none() || model_table.as_deref() == table)
            .map(|m| {
                let short = short_model(m);
                let mut rel_names: BTreeSet<String> = self
                    .prefixed(RefKind::Relation, project, root, short)
                    .into_iter()
                    .map(|e| e.key.to_ascii_lowercase())
                    .collect();
                let source = self.model_source(project, root, caller_text, m);
                if let Some((fqn, _, _)) = &source
                    && (rel_names.is_empty() || m.contains('\\'))
                {
                    for (name, _, _, _) in container::collect_model_relations(project, root, fqn) {
                        rel_names.insert(name.to_ascii_lowercase());
                    }
                }
                (m, short, rel_names, source)
            });
        // 1. Prefer _ide_helper_models.php when present.
        if let Some((m, short, ref rel_names, ref source)) = model_ctx {
            let fqn = source.as_ref().map_or(m, |(f, _, _)| f.as_str()).to_owned();
            for entry in self.ide_helper_entries(project, root, &fqn, short, rel_names) {
                if seen.insert(entry.key.to_ascii_lowercase()) {
                    entries.push(entry);
                }
            }
        }
        // 2. Database migrations.
        if let Some(t) = resolved_table {
            for entry in self.prefixed(RefKind::Column, project, root, &t) {
                if seen.insert(entry.key.to_ascii_lowercase()) {
                    entries.push(entry);
                }
            }
        }
        // 3. Model source declarations (@property, $fillable, $casts, etc.).
        if let Some((_, _, rel_names, Some((fqn, path, src)))) = model_ctx {
            for entry in container::collect_model_columns(
                project,
                root,
                &fqn,
                &rel_names,
                Some((path.as_str(), src.as_str())),
            ) {
                if seen.insert(entry.key.to_ascii_lowercase()) {
                    entries.push(entry);
                }
            }
        }
        entries
    }

    fn prefixed(
        &mut self,
        kind: RefKind,
        project: &Project,
        root: &str,
        prefix: &str,
    ) -> Vec<Entry> {
        let prefix = format!("{prefix}.");
        self.cache
            .get(kind, project, root)
            .iter()
            .filter_map(|e| {
                let key = e.key.strip_prefix(&prefix)?;
                Some(Entry {
                    key: key.to_owned(),
                    ..e.clone()
                })
            })
            .collect()
    }

    fn resolve(
        &mut self,
        want: &Want,
        project: &Project,
        root: &str,
        doc: &Document,
    ) -> (RefKind, Vec<Entry>) {
        match want {
            Want::Kind(RefKind::Ability) => {
                let mut entries = self.cache.get(RefKind::Ability, project, root).to_vec();
                entries.extend(
                    self.cache
                        .get(RefKind::Permission, project, root)
                        .iter()
                        .cloned(),
                );
                (RefKind::Ability, entries)
            }
            Want::Kind(kind) => (*kind, self.cache.get(*kind, project, root).to_vec()),
            Want::OpenApiRef => {
                let entries = self
                    .cache
                    .get(RefKind::OpenApi, project, root)
                    .iter()
                    .filter(|e| !e.key.starts_with("tags/"))
                    .map(|e| Entry {
                        key: format!("#/components/{}", e.key),
                        ..e.clone()
                    })
                    .collect();
                (RefKind::OpenApi, entries)
            }
            Want::OpenApiSection(section) => {
                let prefix = format!("{section}/");
                let entries = self
                    .cache
                    .get(RefKind::OpenApi, project, root)
                    .iter()
                    .filter_map(|e| {
                        Some(Entry {
                            key: e.key.strip_prefix(&prefix)?.to_owned(),
                            ..e.clone()
                        })
                    })
                    .collect();
                (RefKind::OpenApi, entries)
            }
            Want::Static(values) => (RefKind::Rule, fixed_entries(values)),
            Want::Container => {
                let framework = self.cache.framework(root);
                if framework.container.is_empty() {
                    (RefKind::Rule, fixed_entries(&refs::CONTAINER))
                } else {
                    let entries = framework
                        .container
                        .iter()
                        .map(|(k, class)| Entry::new(k, Some(class.clone()), "", Range::default()))
                        .collect();
                    (RefKind::Rule, entries)
                }
            }
            Want::CastTypes => {
                let framework = self.cache.framework(root);
                if framework.casts.is_empty() {
                    return (RefKind::Rule, fixed_entries(&refs::CAST_TYPES));
                }
                let mut entries: Vec<Entry> = refs::CAST_TYPES
                    .iter()
                    .filter(|(k, _)| {
                        if k.contains('\\') {
                            framework.has_class(k)
                        } else {
                            framework.casts.iter().any(|c| c == k)
                        }
                    })
                    .map(|(k, d)| Entry::new(*k, Some((*d).to_owned()), "", Range::default()))
                    .collect();
                for cast in &framework.casts {
                    if !entries.iter().any(|e| &e.key == cast) {
                        entries.push(Entry::new(
                            cast,
                            Some("cast type".into()),
                            "",
                            Range::default(),
                        ));
                    }
                }
                (RefKind::Rule, entries)
            }
            Want::SchemaProperties(call_start) => {
                (RefKind::Column, schema_properties(doc, *call_start))
            }
            Want::PathParams(before) => (RefKind::Column, path_params(doc, *before)),
            Want::Paths(base) => (RefKind::Asset, self.path_items(project, root, base)),
            Want::DiskPaths(call_start) => {
                let config = project
                    .read_file("config/filesystems.php")
                    .unwrap_or_default();
                let disk = helpers::disk_before(&doc.text, *call_start);
                let entries = helpers::disk_root(&config, disk.as_deref())
                    .map(|base| self.path_items(project, root, &base))
                    .unwrap_or_default();
                (RefKind::Asset, entries)
            }
            Want::RequestFields => (
                RefKind::Column,
                self.request_fields(project, root, &doc.text, is_blade(&doc.path)),
            ),
            Want::RoutePaths => {
                let mut seen = BTreeSet::new();
                let mut entries = Vec::new();
                for kind in [RefKind::Route, RefKind::RouteAction] {
                    for e in self.cache.get(kind, project, root).iter() {
                        let Some((verb, rest)) =
                            e.detail.as_deref().and_then(|d| d.split_once(' '))
                        else {
                            continue;
                        };
                        let uri = rest.split(' ').next().unwrap_or(rest);
                        if uri.starts_with('/') && seen.insert(uri.to_owned()) {
                            entries.push(Entry {
                                key: uri.to_owned(),
                                detail: Some(verb.to_owned()),
                                location: e.location.clone(),
                            });
                        }
                    }
                }
                (RefKind::Route, entries)
            }
            Want::EnumValues {
                model,
                call_start,
                index,
            } => {
                let args = enums::call_args(&doc.text, *call_start);
                let column = enums::value_column(&args, *index).map(str::to_owned);
                let entries = column
                    .zip(self.model_text(project, root, model))
                    .and_then(|(column, model_text)| {
                        let composer = project.read_file("composer.json").unwrap_or_default();
                        enums::of_model(project, &casts::psr4(&composer), &model_text)
                            .into_iter()
                            .find(|e| e.column == column)
                    })
                    .map(|cast| {
                        cast.values
                            .iter()
                            .map(|(case, value)| {
                                Entry::new(
                                    value,
                                    Some(format!("{}::{case}", cast.name)),
                                    "",
                                    Range::default(),
                                )
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                (RefKind::Env, entries)
            }
            Want::Columns { model, table } => {
                let entries = self.columns_for_model(
                    project,
                    root,
                    &doc.text,
                    model.as_deref(),
                    table.as_deref(),
                );
                (RefKind::Column, entries)
            }
            Want::Relations { model, path } => {
                let entries = self
                    .walk_relations(project, root, &doc.text, model, path)
                    .map(|m| {
                        let mut out = if !m.contains('\\') {
                            self.prefixed(RefKind::Relation, project, root, short_model(&m))
                        } else {
                            Vec::new()
                        };
                        let mut seen: BTreeSet<String> =
                            out.iter().map(|e| e.key.to_ascii_lowercase()).collect();
                        if let Some((fqn, _, _)) = self.model_source(project, root, &doc.text, &m) {
                            for (name, kind, target, loc) in
                                container::collect_model_relations(project, root, &fqn)
                            {
                                if !seen.insert(name.to_ascii_lowercase()) {
                                    continue;
                                }
                                let detail = match target {
                                    Some(t) => format!("{kind}({})", short_model(&t)),
                                    None => kind,
                                };
                                out.push(Entry::new(name, Some(detail), &loc.path, loc.range));
                            }
                        }
                        out
                    })
                    .unwrap_or_default();
                (RefKind::Relation, entries)
            }
            Want::RelationColumns { model, path } => {
                let entries = self
                    .walk_relations(project, root, &doc.text, model, path)
                    .map(|m| self.columns_for_model(project, root, &doc.text, Some(&m), None))
                    .unwrap_or_default();
                (RefKind::Column, entries)
            }
            Want::Methods(class) => (
                RefKind::Controller,
                self.prefixed(RefKind::Controller, project, root, class),
            ),
        }
    }

    fn key_of_arg(
        &mut self,
        project: &Project,
        root: &str,
        doc: &Document,
        cursor: usize,
        arg: Option<php::StringArg>,
    ) -> Option<(Want, String, usize, usize)> {
        let blade = is_blade(&doc.path);
        if blade && let Some((kind, start, end)) = tag_at(&doc.text, cursor, &TAGS) {
            return Some((
                Want::Kind(kind),
                doc.text[start..end].to_owned(),
                start,
                end,
            ));
        }
        let mut arg = arg?;
        if !blade {
            self.infer_head(project, root, &doc.text, &mut arg);
        }
        let scope = scope_of(&doc.text);
        let mut seg = refs::segment(&arg, cursor.checked_sub(arg.start)?, &scope)?;
        if !blade {
            Self::resolve_table_alias(&doc.text, arg.call_start, &mut seg.want);
        }
        let key = arg
            .value
            .get(seg.start..seg.end)
            .unwrap_or_default()
            .to_owned();
        Some((seg.want, key, arg.start + seg.start, arg.start + seg.end))
    }

    fn key_at(
        &mut self,
        project: &Project,
        root: &str,
        doc: &Document,
        cursor: usize,
    ) -> Option<(Want, String, usize, usize)> {
        let blade = is_blade(&doc.path);
        let arg = php::arg_at(&doc.text, blade, cursor);
        self.key_of_arg(project, root, doc, cursor, arg)
    }

    fn inlay_hints_at(&mut self, doc: &Document, range: Range) -> Vec<InlayHint> {
        if is_env_file(&doc.path) {
            return Vec::new();
        }
        let Some((project, root)) = self.laravel_project_fast(&doc.path) else {
            return Vec::new();
        };
        let on = |key: &str| host::setting_bool(key).unwrap_or(true);
        let (routes_on, config_on, trans_on) = (
            on("inlayRoutes"),
            on("inlayConfig"),
            on("inlayTranslations"),
        );
        if !routes_on && !config_on && !trans_on {
            return Vec::new();
        }
        self.unreported_changes_throttled(&project, &root);
        let text = &doc.text;
        let own = project::rel(&root, &doc.path).replace('\\', "/");
        let blade = is_blade(&doc.path);
        let lines = Lines::new(text);
        let (vis_start, vis_end) =
            lines.line_range_bytes(text.len(), range.start.line, range.end.line);
        let mut hints = Vec::new();
        if routes_on && !blade && own.starts_with("routes/") {
            hints.extend(inlays::route_definitions(text));
        }
        if routes_on
            && !blade
            && own.contains("Http/Controllers/")
            && let Some(class) = parse_class(text)
        {
            let visible_methods: Vec<_> = class
                .methods
                .iter()
                .filter(|m| m.public && m.body.0 > 0 && m.body.0 >= vis_start && m.start <= vis_end)
                .collect();
            if !visible_methods.is_empty() {
                let actions = self.cache.get(RefKind::RouteAction, &project, &root);
                let mut by_method: BTreeMap<&str, Vec<String>> = BTreeMap::new();
                for e in actions.iter() {
                    let Some((owner, method)) = e.key.split_once('@') else {
                        continue;
                    };
                    if owner.rsplit('\\').next() == Some(class.name.as_str()) {
                        by_method
                            .entry(method)
                            .or_default()
                            .push(e.detail.clone().unwrap_or_default());
                    }
                }
                for method in visible_methods {
                    let Some(label) = by_method
                        .get(method.name.as_str())
                        .and_then(|d| inlays::method_label(&method.name, d))
                    else {
                        continue;
                    };
                    hints.push(inlays::Hint {
                        at: inlays::signature_end(text, method.start, method.body.0 - 1),
                        label,
                        tooltip: Some("Routes that run this method".into()),
                    });
                }
            }
        }
        let scope = scope_of(text);
        let found_usages = inlays::collect_usages(
            text, blade, &scope, vis_start, vis_end, routes_on, config_on, trans_on,
        );
        if !found_usages.is_empty() {
            let (mut route_count, mut config_count, mut trans_count) = (0usize, 0usize, 0usize);
            for (kind, _, _) in &found_usages {
                match kind {
                    RefKind::Route => route_count += 1,
                    RefKind::Config => config_count += 1,
                    RefKind::Translation => trans_count += 1,
                    _ => {}
                }
            }
            let empty = std::rc::Rc::new(Vec::new());
            let route_entries = if route_count > 0 {
                self.cache.get(RefKind::Route, &project, &root)
            } else {
                empty.clone()
            };
            let config_entries = if config_count > 0 {
                self.cache.get(RefKind::Config, &project, &root)
            } else {
                empty.clone()
            };
            let trans_entries = if trans_count > 0 {
                self.cache.get(RefKind::Translation, &project, &root)
            } else {
                empty
            };
            let route_map: Option<BTreeMap<&str, &Entry>> = (route_count >= 4).then(|| {
                let mut m = BTreeMap::new();
                for e in route_entries.iter() {
                    m.entry(e.key.as_str()).or_insert(e);
                }
                m
            });
            let config_map: Option<BTreeMap<&str, &Entry>> = (config_count >= 4).then(|| {
                let mut m = BTreeMap::new();
                for e in config_entries.iter() {
                    m.entry(e.key.as_str()).or_insert(e);
                }
                m
            });
            let trans_map: Option<BTreeMap<&str, (String, String)>> =
                (trans_count >= 4).then(|| {
                    let mut m = BTreeMap::new();
                    for e in trans_entries.iter() {
                        if !m.contains_key(e.key.as_str())
                            && let Some(d) = e.detail.as_deref()
                            && let Some(pair) = inlays::translation_label(d)
                        {
                            m.insert(e.key.as_str(), pair);
                        }
                    }
                    m
                });
            for (kind, key, at) in found_usages {
                let resolved = match kind {
                    RefKind::Route => {
                        let entry = match &route_map {
                            Some(m) => m.get(key.as_str()).copied(),
                            None => route_entries.iter().find(|e| e.key == key),
                        };
                        entry
                            .and_then(|e| inlays::route_label(e.detail.as_deref()?))
                            .map(|l| (l, None))
                    }
                    RefKind::Config => {
                        let entry = match &config_map {
                            Some(m) => m.get(key.as_str()).copied(),
                            None => config_entries.iter().find(|e| e.key == key),
                        };
                        entry.and_then(|e| {
                            let file = project::rel(&root, &e.location.path).replace('\\', "/");
                            inlays::config_label(e.detail.as_deref()?, &file).map(|l| (l, None))
                        })
                    }
                    RefKind::Translation => {
                        let pair = match &trans_map {
                            Some(m) => m.get(key.as_str()).cloned(),
                            None => trans_entries
                                .iter()
                                .filter(|e| e.key == key)
                                .find_map(|e| inlays::translation_label(e.detail.as_deref()?)),
                        };
                        pair.map(|(l, locale)| (l, Some(format!("Text in {locale}"))))
                    }
                    _ => None,
                };
                if let Some((label, tooltip)) = resolved {
                    hints.push(inlays::Hint {
                        at,
                        label: inlays::shorten(&label),
                        tooltip,
                    });
                }
            }
        }
        hints.sort_by_key(|h| h.at);
        hints
            .into_iter()
            .filter_map(|h| {
                let position = lines.position(text, h.at);
                if position.line < range.start.line || position.line > range.end.line {
                    return None;
                }
                let mut hint = InlayHint::new(position, h.label).padding_left();
                if let Some(tooltip) = h.tooltip {
                    hint = hint.tooltip(tooltip);
                }
                Some(hint)
            })
            .collect()
    }

    fn hover_at(&mut self, doc: &Document, at: Position) -> Option<Hover> {
        if is_env_file(&doc.path) {
            return None;
        }
        let (project, root) = self.laravel_project_fast(&doc.path)?;
        let cursor = offset(&doc.text, at)?;
        let blade = is_blade(&doc.path);
        if !line_has_quote(&doc.text, cursor) {
            if !blade {
                return None;
            }
            let start = doc.text[..cursor].rfind('\n').map_or(0, |i| i + 1);
            let end = doc.text[cursor..]
                .find('\n')
                .map_or(doc.text.len(), |i| cursor + i);
            if !doc.text[start..end].contains('<') {
                return None;
            }
        }
        let (want, key, start, end) = self.key_at(&project, &root, doc, cursor)?;
        let Want::Kind(kind) = want else {
            return None;
        };
        if key.is_empty() || doc.text.get(start..end) != Some(key.as_str()) {
            return None;
        }
        self.unreported_changes_throttled(&project, &root);
        let (_, entries) = self.resolve(&want, &project, &root, doc);
        let found: Vec<Entry> = entries.into_iter().filter(|e| e.key == key).collect();
        let actions: Vec<String> = if kind == RefKind::Route {
            let suffix = format!(" · {key}");
            self.cache
                .get(RefKind::RouteAction, &project, &root)
                .iter()
                .filter(|e| e.detail.as_deref().is_some_and(|d| d.ends_with(&suffix)))
                .map(|e| {
                    let (class, method) = e.key.split_once('@').unwrap_or((&e.key, ""));
                    let class = class.rsplit('\\').next().unwrap_or(class);
                    if method.is_empty() {
                        class.to_owned()
                    } else {
                        format!("{class}@{method}")
                    }
                })
                .collect()
        } else {
            Vec::new()
        };
        let markdown = hovers::markdown(kind, &key, &found, &actions, &root)?;
        let lines = Lines::new(&doc.text);
        Some(Hover::new(markdown).range(lines.range(&doc.text, start, end)))
    }

    fn references(&mut self, doc: &Document) -> Option<(Project, String, References)> {
        let (project, root) = self.laravel_project(&doc.path)?;
        let scope = scope_of(&doc.text);
        let refs = php::args_in(&doc.text, is_blade(&doc.path))
            .into_iter()
            .flat_map(|a| {
                refs::segments(&a, &scope)
                    .into_iter()
                    .map(move |s| (s, a.clone()))
            })
            .collect();
        Some((project, root, refs))
    }

    fn inspect(&mut self, path: &str, text: &str) -> Vec<Diagnostic> {
        let doc = Document {
            path: path.to_owned(),
            language: "php".into(),
            version: 0,
            text: text.to_owned(),
        };
        let Some((project, root, refs)) = self.references(&doc) else {
            return Vec::new();
        };
        let livewire = self.livewire_checked(&project);
        let inertia = self.inertia_checked(&project, &root);
        let enabled = |kind: RefKind| match kind {
            RefKind::Config => host::setting_bool("unknownConfigInspection").unwrap_or(true),
            RefKind::Livewire => {
                livewire && host::setting_bool("unknownLivewireInspection").unwrap_or(true)
            }
            RefKind::InertiaPage => {
                inertia && host::setting_bool("unknownInertiaInspection").unwrap_or(true)
            }
            RefKind::View => host::setting_bool("unknownViewInspection").unwrap_or(true),
            RefKind::Route => host::setting_bool("unknownRouteInspection").unwrap_or(false),
            RefKind::Middleware | RefKind::Ability => {
                host::setting_bool("unknownAuthInspection").unwrap_or(false)
            }
            RefKind::Rule => host::setting_bool("unknownRuleInspection").unwrap_or(true),
            _ => false,
        };
        let lines = Lines::new(text);
        let mut out = Vec::new();
        let mut key_sets: BTreeMap<RefKind, BTreeSet<String>> = BTreeMap::new();
        let mut trans_index: Option<TranslationIndex> = None;
        let check_trans = host::setting_bool("missingTranslationInspection").unwrap_or(true);
        let check_openapi = host::setting_bool("unknownOpenApiRefInspection").unwrap_or(true);
        for (seg, arg) in refs {
            if seg.want == Want::OpenApiRef {
                let Some(component) = arg.value.strip_prefix("#/components/") else {
                    continue;
                };
                if !arg.closed || !check_openapi {
                    continue;
                }
                let known_set = key_sets.entry(RefKind::OpenApi).or_insert_with(|| {
                    self.cache
                        .get(RefKind::OpenApi, &project, &root)
                        .iter()
                        .map(|e| e.key.clone())
                        .collect()
                });
                if known_set.contains(component) {
                    continue;
                }
                out.push(
                    Diagnostic::new(
                        lines.range(text, arg.start, arg.end),
                        Severity::Warning,
                        format!("OpenAPI component '{}' not found", arg.value),
                    )
                    .code("laravel.unknown-openapi-ref"),
                );
                continue;
            }
            let Want::Kind(kind) = seg.want else { continue };
            let value = &arg.value[seg.start.min(arg.value.len())..seg.end.min(arg.value.len())];
            if kind == RefKind::Translation && arg.closed && !arg.concat && check_trans {
                let (all_locales, by_key) = trans_index.get_or_insert_with(|| {
                    let entries = self.cache.get(RefKind::Translation, &project, &root);
                    let mut all = BTreeSet::new();
                    let mut map: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
                    for e in entries.iter() {
                        let d = e.detail.as_deref().unwrap_or_default();
                        let locale = d.split_once(": ").map_or(d, |(l, _)| l);
                        if !locale.is_empty() {
                            all.insert(locale.to_owned());
                            map.entry(e.key.clone())
                                .or_default()
                                .insert(locale.to_owned());
                        }
                    }
                    (all, map)
                });
                if all_locales.len() >= 2
                    && let Some(have) = by_key.get(value)
                {
                    let missing: Vec<&str> =
                        all_locales.difference(have).map(String::as_str).collect();
                    if !missing.is_empty() {
                        out.push(
                            Diagnostic::new(
                                lines.range(text, arg.start + seg.start, arg.start + seg.end),
                                Severity::Warning,
                                format!(
                                    "Translation '{value}' is missing in {}",
                                    missing.join(", ")
                                ),
                            )
                            .code("laravel.missing-translation"),
                        );
                    }
                }
                continue;
            }
            if !arg.closed || arg.concat || !enabled(kind) || !refs::checkable(kind, value) {
                continue;
            }
            let known = if kind == RefKind::Config {
                let entries = self.cache.get(kind, &project, &root);
                !missing::config_unknown(&entries, value)
            } else {
                let known_set = key_sets.entry(kind).or_insert_with(|| {
                    self.cache
                        .get(kind, &project, &root)
                        .iter()
                        .map(|e| e.key.clone())
                        .collect()
                });
                known_set.contains(value)
            };
            if known {
                continue;
            }
            let label = match kind {
                RefKind::Config => "Config key",
                RefKind::Livewire => "Livewire component",
                RefKind::InertiaPage => "Inertia page",
                RefKind::View => "View",
                RefKind::Route => "Route",
                RefKind::Middleware => "Middleware",
                RefKind::Ability => "Ability",
                _ => "Validation rule",
            };
            out.push(
                Diagnostic::new(
                    lines.range(text, arg.start + seg.start, arg.start + seg.end),
                    Severity::Warning,
                    format!("{label} '{value}' not found"),
                )
                .code(format!(
                    "laravel.unknown-{}",
                    label.to_lowercase().replace(' ', "-")
                )),
            );
        }
        let found = self.cached_findings(&project, &root, path, text);
        out.extend(Self::finding_diagnostics(text, &found));
        out.extend(self.missing_diagnostics(&project, &root, path, text));
        out
    }

    fn publish(&mut self, path: &str) {
        if self.publish_env(path) || !path.ends_with(".php") {
            return;
        }
        let Some(project) = project_of(path) else {
            return;
        };
        let Some(text) = project
            .read_file(path)
            .or_warn(&format!("reading {path} for diagnostics"))
        else {
            return;
        };
        if is_blade(path) {
            if self.blade_published.len() >= 64 {
                self.blade_published.clear();
            }
            self.blade_published.insert(path.to_owned());
        }
        let mut items = self.inspect(path, &text);
        if let Some(found) = self.analysis.get(path) {
            items.extend(found.iter().cloned());
        }
        host::publish_diagnostics(path, &items)
            .or_error(&format!("publishing diagnostics for {path}"));
    }

    fn artisan_terminal(&self, ctx: &Invocation, command: &str) -> Result<Option<String>, Error> {
        let project = ctx.project().ok_or("open a Laravel project first")?;
        let mode = runner::detect(&project);
        host::open_terminal(
            &format!("artisan {command}"),
            mode.program(),
            &mode.args(&[command.to_owned()], true),
        )?;
        Ok(None)
    }

    fn model_doc_action(
        &mut self,
        doc: &Document,
        project: &Project,
        root: &str,
        cursor: usize,
    ) -> Option<CodeAction> {
        if is_blade(&doc.path) || !doc.path.ends_with(".php") {
            return None;
        }
        let class = parse_class(&doc.text)?;
        let header_start = doc.text[..class.start].rfind('\n').map_or(0, |i| i + 1);
        let header_end = doc.text[class.start..]
            .find('{')
            .map_or(doc.text.len(), |i| class.start + i);
        if cursor < header_start.saturating_sub(200) || cursor > header_end {
            return None;
        }
        if !is_model(&class) {
            return None;
        }
        let models = self.cache.get(RefKind::Model, project, root);
        let table = models
            .iter()
            .find(|e| e.key == class.name)
            .and_then(|e| e.detail.as_deref())
            .map(|d| d.trim_start_matches("table ").to_owned())
            .unwrap_or_else(|| index::table_for(&class));
        let prefix = format!("{table}.");
        let columns: Vec<(String, String)> = self
            .cache
            .get(RefKind::Column, project, root)
            .iter()
            .filter_map(|e| {
                e.key
                    .strip_prefix(&prefix)
                    .map(|c| (c.to_owned(), e.detail.clone().unwrap_or_default()))
            })
            .collect();
        let rel_prefix = format!("{}.", class.name);
        let relations: Vec<(String, String)> = self
            .cache
            .get(RefKind::Relation, project, root)
            .iter()
            .filter_map(|e| {
                e.key
                    .strip_prefix(&rel_prefix)
                    .map(|r| (r.to_owned(), e.detail.clone().unwrap_or_default()))
            })
            .collect();
        let edit = modeldoc::docblock(&doc.text, class.start, &columns, &relations)?;
        Some(CodeAction {
            title: format!(
                "Generate @property PHPDoc for {} ({} columns, {} relations)",
                class.name,
                columns.len(),
                relations.len()
            ),
            kind: Some("refactor".into()),
            preferred: false,
            data: None,
            edits: vec![(
                doc.path.clone(),
                vec![TextEdit {
                    range: Range::new(
                        position(&doc.text, edit.start),
                        position(&doc.text, edit.end),
                    ),
                    text: edit.text,
                }],
            )],
        })
    }

    fn related_file(&mut self, ctx: &Invocation) -> Result<Option<String>, Error> {
        let editor = ctx.editor().ok_or("open a file first")?;
        let path = editor.path();
        let (project, root) = self
            .laravel_project(&path)
            .ok_or("this file is not in a Laravel project")?;
        let rel = project::rel(&root, &path).replace('\\', "/");
        let candidates = related_candidates(&rel);
        for c in &candidates {
            if project.read_file(c).is_ok() {
                host::open_location(c, 0, 0)?;
                return Ok(Some(format!("Opened {c}")));
            }
        }
        if candidates.is_empty() {
            Err("no related file: open a Livewire or Blade component class or its view".into())
        } else {
            Err(format!("{} does not exist yet", candidates[0]).into())
        }
    }

    fn missing_locales(
        &mut self,
        project: &Project,
        root: &str,
        key: &str,
    ) -> (Vec<String>, Option<String>, bool) {
        let entries = self.cache.get(RefKind::Translation, project, root);
        let locale_of = |detail: &Option<String>| {
            let d = detail.as_deref().unwrap_or_default();
            d.split_once(": ").map_or(d, |(l, _)| l).to_owned()
        };
        let all: std::collections::BTreeSet<String> = entries
            .iter()
            .map(|e| locale_of(&e.detail))
            .filter(|l| !l.is_empty())
            .collect();
        let mut have = std::collections::BTreeSet::new();
        let mut text = None;
        let mut json = false;
        for e in entries.iter().filter(|e| e.key == key) {
            have.insert(locale_of(&e.detail));
            json |= e.location.path.ends_with(".json");
            if text.is_none() {
                text = e
                    .detail
                    .as_deref()
                    .and_then(|d| d.split_once(": "))
                    .map(|(_, v)| v.trim_matches(['\'', '"']).to_owned())
                    .filter(|v| !v.is_empty());
            }
        }
        if have.is_empty() || all.len() < 2 {
            return (Vec::new(), None, json);
        }
        (all.difference(&have).cloned().collect(), text, json)
    }

    fn translation_actions(&mut self, project: &Project, root: &str, key: &str) -> Vec<CodeAction> {
        let locale = if self.cache.locale.is_empty() {
            "en".to_owned()
        } else {
            self.cache.locale.clone()
        };
        self.translation_actions_in(project, root, key, &locale, None)
    }

    fn translation_actions_in(
        &mut self,
        project: &Project,
        root: &str,
        key: &str,
        locale: &str,
        value: Option<&str>,
    ) -> Vec<CodeAction> {
        let mut out = Vec::new();
        let existing = |name: String| {
            ["lang", "resources/lang"].iter().find_map(|dir| {
                let relative = format!("{dir}/{name}");
                project
                    .read_file(&relative)
                    .ok()
                    .map(|text| (relative, text))
            })
        };
        if let Some((file, rest)) = key.split_once('.')
            && !key.contains(' ')
            && let Some((relative, text)) = existing(format!("{locale}/{file}.php"))
            && let Some(close) = text.rfind(']')
        {
            let before = text[..close].trim_end();
            let comma = if before.ends_with('[') || before.ends_with(',') {
                ""
            } else {
                ","
            };
            let insert_at = before.len();
            let escaped = rest.replace('\'', "\\'");
            let shown = value.unwrap_or(rest).replace('\'', "\\'");
            let pos = position(&text, insert_at);
            out.push(CodeAction {
                title: format!("Add '{key}' to {relative}"),
                kind: Some("quickfix".into()),
                preferred: true,
                data: None,
                edits: vec![(
                    join(root, &relative),
                    vec![TextEdit {
                        range: Range::new(pos, pos),
                        text: format!("{comma}\n    '{escaped}' => '{shown}',"),
                    }],
                )],
            });
        }
        if let Some((relative, text)) = existing(format!("{locale}.json"))
            && let Some(close) = text.rfind('}')
        {
            let before = text[..close].trim_end();
            let comma = if before.ends_with('{') { "" } else { "," };
            let escaped = key.replace('\\', "\\\\").replace('"', "\\\"");
            let shown = value.map_or_else(
                || escaped.clone(),
                |v| v.replace('\\', "\\\\").replace('"', "\\\""),
            );
            let pos = position(&text, before.len());
            out.push(CodeAction {
                title: format!("Add '{key}' to {relative}"),
                kind: Some("quickfix".into()),
                preferred: out.is_empty(),
                data: None,
                edits: vec![(
                    join(root, &relative),
                    vec![TextEdit {
                        range: Range::new(pos, pos),
                        text: format!("{comma}\n    \"{escaped}\": \"{shown}\""),
                    }],
                )],
            });
        }
        out
    }
}

fn php_snippets(text: &str, cursor: usize, at: Position) -> Vec<CompletionItem> {
    let Some(start) = snippets::word_at(text, cursor) else {
        return Vec::new();
    };
    snippets::items(text, cursor, Range::new(position(text, start), at))
}

fn fixed_entries(values: &[(&str, &str)]) -> Vec<Entry> {
    values
        .iter()
        .map(|(k, d)| {
            Entry::new(
                *k,
                (!d.is_empty()).then(|| (*d).to_owned()),
                "",
                Range::default(),
            )
        })
        .collect()
}

fn items(kind: RefKind, entries: &[Entry], typed: &str, replace: Range) -> Vec<CompletionItem> {
    let typed = typed.to_lowercase();
    let mut seen = BTreeSet::new();
    entries
        .iter()
        .filter(|e| e.key.to_lowercase().contains(&typed) && seen.insert(e.key.clone()))
        .take(MAX_COMPLETIONS)
        .map(|e| {
            let rank = if e.key.to_lowercase().starts_with(&typed) {
                '0'
            } else {
                '1'
            };
            CompletionItem {
                detail: e.detail.clone(),
                replace: Some(replace),
                sort_text: Some(format!("{rank}{}", e.key)),
                ..CompletionItem::new(&e.key, kind.completion_kind())
            }
        })
        .collect()
}

impl Providers for Laravel {
    fn completion(
        &mut self,
        doc: &Document,
        at: Position,
        _trigger: Option<&str>,
    ) -> Vec<CompletionItem> {
        let Some((project, root)) = self.laravel_project_fast(&doc.path) else {
            return Vec::new();
        };
        let Some(cursor) = offset(&doc.text, at) else {
            return Vec::new();
        };
        let blade = is_blade(&doc.path);
        let open_arg = php::open_arg_at(&doc.text, blade, cursor);
        if open_arg.is_none()
            && let Some((members, start)) = container::members_at(&project, &doc.text, cursor)
        {
            let replace = Range::new(position(&doc.text, start), at);
            let out = object_items(&members, &doc.text[start..cursor], replace);
            if !out.is_empty() {
                return out;
            }
        }
        if !self.cache.has_framework(&root) {
            let _task = host::begin_task("Indexing the Laravel project", false);
            self.cache.load_framework(&project, &root);
        }
        self.unreported_changes(&project, &root);
        if is_env_file(&doc.path) {
            return self.env_completion(&project, &root, doc, cursor, at);
        }
        if let Some(items) = self.tool_completion(&project, &root, doc, cursor) {
            return items;
        }
        if let Some((accessor, start)) = pivot_access(&doc.text, cursor) {
            let prefix = format!("{accessor}.");
            let entries: Vec<Entry> = self
                .cache
                .get(RefKind::Pivot, &project, &root)
                .iter()
                .filter_map(|e| {
                    Some(Entry {
                        key: e.key.strip_prefix(&prefix)?.to_owned(),
                        ..e.clone()
                    })
                })
                .collect();
            if !entries.is_empty() {
                return items(
                    RefKind::Column,
                    &entries,
                    &doc.text[start..cursor],
                    Range::new(position(&doc.text, start), at),
                );
            }
        }
        if !blade
            && doc.path.ends_with(".php")
            && let Some(start) = namespaces::typed_at(&doc.text, cursor)
        {
            let composer = project.read_file("composer.json").unwrap_or_default();
            let found =
                namespaces::for_path(project::rel(&root, &doc.path), &casts::psr4(&composer));
            let replace = Range::new(position(&doc.text, start), at);
            return namespaces::items(&found, &doc.text, start, cursor, replace);
        }
        if !blade
            && let Some(found) = self.closure_items(&project, &root, doc, cursor, at)
            && !found.is_empty()
        {
            return found;
        }
        let mut static_items = Vec::new();
        if !blade
            && doc.path.ends_with(".php")
            && let Some((slot, start)) = statics::slot_at(&doc.text, cursor)
        {
            let candidates = self.static_candidates(&project, &root);
            let found = statics::items(
                slot,
                &doc.text,
                &doc.text[start..cursor],
                Range::new(position(&doc.text, start), at),
                &candidates,
            );
            if slot == statics::Slot::CastValue {
                return found;
            }
            static_items = found;
        }
        if open_arg.is_none()
            && let Some(found) = self.eloquent_members(&project, &root, doc, cursor, at)
            && !found.is_empty()
        {
            return found;
        }
        if blade && let Some(start) = directives::typed_at(&doc.text, cursor) {
            let framework = self.cache.framework(&root);
            let mut entries =
                directives::builtin(&framework, |package| framework.has_package(package));
            entries.extend(
                self.cache
                    .get(RefKind::Directive, &project, &root)
                    .iter()
                    .cloned(),
            );
            let typed = &doc.text[start + 1..cursor];
            let replace = Range::new(position(&doc.text, start), at);
            let mut out: Vec<CompletionItem> = items(RefKind::Directive, &entries, typed, replace)
                .into_iter()
                .map(|mut item| {
                    item.label = format!("@{}", item.label);
                    item.insert_text = item.label.clone();
                    item
                })
                .collect();
            out.extend(snippets::blade_items(typed, replace, |directive| {
                entries
                    .iter()
                    .any(|e| e.key.eq_ignore_ascii_case(directive))
            }));
            return out;
        }
        if blade && let Some((kind, start, _)) = tag_at(&doc.text, cursor, &TAGS) {
            let entries = self.cache.get(kind, &project, &root);
            return items(
                kind,
                &entries,
                &doc.text[start..cursor],
                Range::new(position(&doc.text, start), at),
            );
        }
        if !blade && let Some((slot, start)) = hierarchy::slot_at(&doc.text, cursor) {
            let symbols = self.project_symbols(&root);
            let composer = project.read_file("composer.json").unwrap_or_default();
            let framework = self.cache.framework(&root);
            return hierarchy::items(
                slot,
                &doc.text,
                project::rel(&root, &doc.path),
                start,
                at,
                &hierarchy::Installed {
                    composer: &composer,
                    framework_has: &|fqn| framework.has_class(fqn),
                },
                &symbols,
            );
        }
        if !blade
            && open_arg.is_none()
            && let Some(ctx) = members::context(&doc.text, cursor)
        {
            let scope = scope_of(&doc.text);
            if let (true, Some(class)) = (scope.model, scope.class.as_deref()) {
                let mut out = self.member_items(&project, &root, class, &doc.text, &ctx, at);
                out.extend(php_snippets(&doc.text, cursor, at));
                out.extend(self.relation_snippets(&project, &root, class, &doc.text, cursor, at));
                out.extend(static_items);
                return out;
            }
        }
        let Some(mut arg) = open_arg else {
            return if blade {
                Vec::new()
            } else {
                let mut out = php_snippets(&doc.text, cursor, at);
                out.extend(static_items);
                out
            };
        };
        if !blade {
            self.infer_head(&project, &root, &doc.text, &mut arg);
        }
        let scope = scope_of(&doc.text);
        let within = cursor - arg.start;
        let Some(mut seg) = refs::segment(&arg, within, &scope) else {
            return Vec::new();
        };
        if !blade {
            Self::resolve_table_alias(&doc.text, arg.call_start, &mut seg.want);
        }
        let (kind, entries) = self.resolve(&seg.want, &project, &root, doc);
        let start = (arg.start + seg.start).min(cursor);
        let quote = doc.text[..arg.start]
            .chars()
            .last()
            .filter(|c| matches!(c, '\'' | '"'));
        let segmented = matches!(
            seg.want,
            Want::Kind(RefKind::Rule | RefKind::Middleware) | Want::Columns { .. }
        );
        let end = cursor
            + doc.text[cursor..]
                .find(|c: char| {
                    Some(c) == quote || c == '\n' || c == '|' || segmented && matches!(c, ',' | ':')
                })
                .unwrap_or(0);
        items(
            kind,
            &entries,
            &doc.text[start..cursor],
            Range::new(position(&doc.text, start), position(&doc.text, end)),
        )
    }

    fn definition(&mut self, doc: &Document, at: Position) -> Vec<Location> {
        let Some((project, root)) = self.laravel_project_fast(&doc.path) else {
            return Vec::new();
        };
        let Some(cursor) = offset(&doc.text, at) else {
            return Vec::new();
        };
        let own = project::rel(&root, &doc.path).replace('\\', "/");
        if !is_blade(&doc.path) {
            let routes =
                self.controller_method_routes(&project, &root, &doc.path, &doc.text, cursor);
            if !routes.is_empty() {
                return routes;
            }
            // Resolve route string actions before warm_up: indexing all module routes
            // inside a cold warm-up slice can exhaust the WASM fuel budget and abort.
            if own.starts_with("routes/") || modules::route_file_source(&own).is_some() {
                let targets = self.route_targets(&project, &root, &doc.path, &doc.text, cursor);
                if !targets.is_empty() {
                    return targets;
                }
            }
        }
        self.unreported_changes_throttled(&project, &root);
        if is_env_file(&doc.path) {
            let line_start = doc.text[..cursor].rfind('\n').map_or(0, |i| i + 1);
            let line = &doc.text[line_start..];
            let line = line[..line.find('\n').unwrap_or(line.len())].trim_start();
            let line = line.strip_prefix("export ").unwrap_or(line);
            let Some((key, _)) = line.split_once('=') else {
                return Vec::new();
            };
            let key = key.trim();
            return self
                .cache
                .get(RefKind::Config, &project, &root)
                .iter()
                .filter(|e| e.detail.as_deref().and_then(dotenv::env_key) == Some(key))
                .map(|e| e.location.clone())
                .collect();
        }
        if let Some(found) = self.config_key_usages(&project, &root, doc, cursor) {
            return found;
        }
        let blade = is_blade(&doc.path);
        let arg_at_cursor = php::arg_at(&doc.text, blade, cursor);
        if !blade
            && let Some(arg) = arg_at_cursor.as_ref()
            && let Some(key) = hubtabs::cache_key(arg)
            && project.read_file(&hubtabs::file_path("cache")).is_ok()
        {
            self.remember_hub_filter("cache", key);
            return vec![Location {
                path: project::join(&root, &hubtabs::file_path("cache")),
                range: Range::default(),
            }];
        }
        if !blade
            && let Some(arg) = arg_at_cursor.as_ref()
            && arg.arg == 0
            && arg.callee.kind == php::CallKind::Static
            && arg.callee.class.as_deref() == Some("gate")
            && arg.callee.name == "define"
            && !arg.value.is_empty()
        {
            return renames::usage_locations(&project, &root, doc, RefKind::Ability, &arg.value);
        }
        if !blade
            && let Some(name) = eloquent::scope_at(&doc.text, cursor)
            && let Some(model) = scope_of(&doc.text).class
        {
            return renames::locations_matching(&project, &root, doc, |text, blade| {
                eloquent::scope_calls(&usages::clean(text, blade), &model, &name)
            });
        }
        if let Some(found) = self.declaration_usages(&project, &root, doc, cursor) {
            return found;
        }
        if !blade && let Some(found) = container::definition(&project, &root, &doc.text, cursor) {
            return vec![found];
        }
        if !blade && let Some(found) = self.factory_definition(&project, &root, doc, cursor) {
            return found;
        }
        if !blade && let Some(found) = self.scope_call_definition(&project, &root, doc, cursor) {
            return found;
        }
        if arg_at_cursor.is_none()
            && let Some(found) = self.eloquent_definition(&project, &root, doc, cursor)
        {
            return found;
        }
        let Some((want, key, ..)) = self.key_of_arg(&project, &root, doc, cursor, arg_at_cursor)
        else {
            return Vec::new();
        };
        let (_, entries) = self.resolve(&want, &project, &root, doc);
        entries
            .into_iter()
            .filter(|e| {
                e.key == key
                    && !e.location.path.is_empty()
                    && !(e.location.path == doc.path && range_contains(e.location.range, at))
            })
            .map(|e| e.location)
            .collect()
    }

    fn line_markers(&mut self, doc: &Document) -> Vec<LineMarker> {
        self.publish_live(doc);
        let Some((project, root)) = self.laravel_project_fast(&doc.path) else {
            return Vec::new();
        };
        self.remember_original(&root, &doc.path, &doc.text, false);
        let bytes = doc.text.as_bytes();
        let has_marker_kw = [
            b"route".as_slice(),
            b"view",
            b"include",
            b"extends",
            b"component",
            b"each",
        ]
        .iter()
        .any(|kw| {
            bytes.len() >= kw.len() && bytes.windows(kw.len()).any(|w| w.eq_ignore_ascii_case(kw))
        });
        if !has_marker_kw {
            return Vec::new();
        }
        let Some((_, _, refs)) = self.references(doc) else {
            return Vec::new();
        };
        let lines = Lines::new(&doc.text);
        let mut routes_cache: Option<std::rc::Rc<Vec<Entry>>> = None;
        let mut views_cache: Option<std::rc::Rc<Vec<Entry>>> = None;
        let mut out = Vec::new();
        for (seg, arg) in refs {
            if seg.want == Want::Kind(RefKind::Route) && arg.closed && !arg.value.is_empty() {
                let routes = routes_cache
                    .get_or_insert_with(|| self.cache.get(RefKind::Route, &project, &root));
                if let Some(entry) = routes.iter().find(|e| e.key == arg.value) {
                    out.push(LineMarker {
                        line: lines.position(&doc.text, arg.start).line,
                        icon: Some("navigate".into()),
                        tooltip: format!(
                            "Go to route {} ({})",
                            entry.key,
                            entry.detail.as_deref().unwrap_or_default()
                        ),
                        target: Some(entry.location.clone()),
                    });
                }
                continue;
            }
            if seg.want != Want::Kind(RefKind::View) || !arg.closed {
                continue;
            }
            let views =
                views_cache.get_or_insert_with(|| self.cache.get(RefKind::View, &project, &root));
            let Some(entry) = views.iter().find(|e| e.key == arg.value) else {
                continue;
            };
            out.push(LineMarker {
                line: lines.position(&doc.text, arg.start).line,
                icon: Some("navigate".into()),
                tooltip: format!(
                    "Go to view {}",
                    entry.detail.as_deref().unwrap_or(&entry.key)
                ),
                target: Some(entry.location.clone()),
            });
        }
        out
    }

    fn resolve_code_action(
        &mut self,
        doc: &Document,
        action: CodeAction,
    ) -> Result<CodeAction, Error> {
        let title = action.title.clone();
        self.resolve_pending(doc, action)
            .inspect_err(|e| audit::failed(&format!("code action \"{title}\""), e))
    }

    fn code_actions(&mut self, doc: &Document, selection: Range) -> Vec<CodeAction> {
        let Some((project, root)) = self.laravel_project(&doc.path) else {
            return Vec::new();
        };
        let Some(cursor) = offset(&doc.text, selection.start) else {
            return Vec::new();
        };
        let mut fixes = self.fix_actions(&project, &root, doc, cursor);
        self.publish_live(doc);
        fixes.extend(self.rename_actions(&project, &root, doc, cursor));
        fixes.extend(self.form_request_action(&project, doc, cursor));
        if !fixes.is_empty() {
            return fixes;
        }
        if let Some(action) = self.model_doc_action(doc, &project, &root, cursor) {
            return vec![action];
        }
        if !line_has_quote(&doc.text, cursor) {
            return Vec::new();
        }
        let Some(arg) = php::arg_at(&doc.text, is_blade(&doc.path), cursor) else {
            return Vec::new();
        };
        let scope = scope_of(&doc.text);
        let Some(seg) = refs::segment(&arg, cursor - arg.start, &scope) else {
            return Vec::new();
        };
        if seg.want != Want::Kind(RefKind::Translation) || arg.value.is_empty() {
            return Vec::new();
        }
        if self
            .cache
            .get(RefKind::Translation, &project, &root)
            .iter()
            .any(|e| e.key == arg.value)
        {
            let (missing, text, json) = self.missing_locales(&project, &root, &arg.value);
            return missing
                .iter()
                .flat_map(|locale| {
                    self.translation_actions_in(
                        &project,
                        &root,
                        &arg.value,
                        locale,
                        text.as_deref(),
                    )
                })
                .filter(|a| a.edits.iter().all(|(p, _)| p.ends_with(".json") == json))
                .collect();
        }
        self.translation_actions(&project, &root, &arg.value)
    }
}

impl Laravel {
    fn command(&mut self, id: &str, ctx: &Invocation) -> Result<Option<String>, Error> {
        match id {
            "open-hub-tab" => {
                let project = ctx.project().ok_or("open a Laravel project first")?;
                let root = project.root()?;
                self.sync_hub_files(&project, true).map_err(|why| {
                    Error::Failed(format!(
                        "the hub tab files couldn't be written to storage/openidea/hub: {why}"
                    ))
                })?;
                host::open_location(
                    &project::join(&root, &hubtabs::file_path(hubtabs::WHOLE)),
                    0,
                    0,
                )?;
                Ok(None)
            }
            "refresh-index" => {
                self.cache.clear();
                self.projects.clear();
                let project = ctx.project().ok_or("open a Laravel project first")?;
                let root = project.root()?;
                if !project::is_laravel(&project) {
                    return Err("this project is not a Laravel application".into());
                }
                self.statuses.remove(&root);
                self.show_status(&project, &root);
                let _task = host::begin_task("Indexing the Laravel project", false);
                let deadline = std::time::Instant::now() + REFRESH_BUDGET;
                let mut complete = self.cache.warm_until(&project, &root, deadline);
                self.files.remove(&root);
                let left = deadline
                    .saturating_duration_since(std::time::Instant::now())
                    .min(VIEW_SLICE);
                complete &= !left.is_zero() && self.read_project(&project, &root, left);
                let mut counts: Vec<String> = RefKind::ALL
                    .iter()
                    .filter_map(|k| Some((self.cache.built_len(&root, *k)?, k.label())))
                    .filter(|(n, _)| *n > 0)
                    .map(|(n, label)| format!("{n} {label}"))
                    .collect();
                if complete {
                    let statics = self.static_candidates(&project, &root);
                    let facades = statics
                        .iter()
                        .filter(|c| c.detail.starts_with("Laravel"))
                        .count();
                    if facades > 0 {
                        counts.push(format!("{facades} facades and helpers"));
                    }
                }
                let rest = if complete {
                    ""
                } else {
                    "; the rest keeps indexing in the background"
                };
                Ok(Some(format!("Indexed {}{rest}", counts.join(", "))))
            }
            "related-file" => self.related_file(ctx),
            "artisan-optimize-clear" => self.artisan_terminal(ctx, "optimize:clear"),
            "artisan-migrate" => self.artisan_terminal(ctx, "migrate"),
            "artisan-tinker" => self.artisan_terminal(ctx, "tinker"),
            "copy-query-sql" => self.copy_query_sql(ctx),
            "run-in-tinker" => self.run_selection_in_tinker(ctx),
            "extract-form-request" => self.extract_form_request(ctx),
            "generate-test" => self.generate_test_command(ctx),
            "artisan-serve" => self.artisan_terminal(ctx, "serve"),
            _ => Err(Error::NotFound(format!("command {id}"))),
        }
    }
}

impl openidea_plugin::Plugin for Laravel {
    fn activate(&mut self, _ctx: &Context) -> Result<(), Error> {
        self.cache.locale = host::setting_string("locale")
            .filter(|l| !l.is_empty())
            .unwrap_or_else(|| "en".into());
        for kind in [
            EventKind::FileOpened,
            EventKind::FileSaved,
            EventKind::VcsChanged,
            EventKind::EditorFocused,
        ] {
            host::subscribe(kind).or_error(&format!("subscribing to {kind:?}"));
        }
        host::subscribe(EventKind::FilesChanged).or_error("subscribing to FilesChanged");
        host::subscribe_paths(EventKind::FilesChanged.name(), &WATCHED)
            .or_error("filtering FilesChanged");
        for project in host::projects()
            .or_error("listing the open projects")
            .unwrap_or_default()
        {
            if let Ok(root) = project.root() {
                let _ = self.laravel_project_fast(&root);
            }
        }
        Ok(())
    }

    fn run_command(
        &mut self,
        id: &str,
        ctx: &Invocation,
        _arg: Option<&str>,
    ) -> Result<Option<String>, Error> {
        let result = self.command(id, ctx);
        if let Err(e) = &result {
            audit::failed(&format!("command {id}"), e);
        }
        result
    }

    fn handle_events(&mut self, events: &[Event], _ctx: &Invocation) {
        let started = std::time::Instant::now();
        let deadline = started + WARM_SLICE;
        let mut spawned = false;
        let mut paths = BTreeSet::new();
        for event in events {
            match event {
                Event::FileSaved(path) => {
                    if let Some(project) = project_of(path)
                        && let Ok(root) = project.root()
                    {
                        let rel_path = project::rel(&root, path).replace('\\', "/");
                        if rel_path == "_ide_helper_models.php" {
                            self.ide_helper.remove(&root);
                        }
                        if rel_path == "config/auth.php"
                            || (rel_path.contains("Providers/")
                                && rel_path.ends_with("Provider.php"))
                        {
                            self.helpers_synced.remove(&root);
                            spawned |= self.sync_helpers(&project);
                        }
                        self.hub_tables = None;
                        if invalidates_facts(&rel_path) {
                            self.facts_cache.remove(&root);
                            self.findings_cache.clear();
                        } else {
                            self.findings_cache.remove(path);
                        }
                        self.live.remove(path);
                        self.reindex_usages(&project, &root, path);
                        self.forget_commands(&root, path);
                        self.cache.invalidate(&root, path);
                        if let Ok(text) = project.read_file(path) {
                            self.remember_original(&root, path, &text, true);
                        }
                        if rel_path.contains("tests/") {
                            self.pest.remove(&root);
                        }
                        if self.laravel_project_fast(path).is_some() {
                            self.tools_on_save(&project, &root, path);
                        }
                    }
                    paths.insert(path.clone());
                }
                Event::FileOpened(path) => {
                    self.index_in_background(path, deadline);
                    self.status_for(path);
                    if let Some(project) = project_of(path)
                        && let Ok(root) = project.root()
                        && let Ok(text) = project.read_file(path)
                    {
                        self.remember_original(&root, path, &text, true);
                        let rel_path = project::rel(&root, path).replace('\\', "/");
                        self.store(&root).set_config_usages(&rel_path, &text);
                    }
                    paths.insert(path.clone());
                }
                Event::FilesChanged(changed) => {
                    let all: Vec<&String> = changed
                        .created
                        .iter()
                        .chain(&changed.modified)
                        .chain(&changed.removed)
                        .collect();
                    if all.len() > MANY_CHANGES {
                        self.forget_everything();
                    } else {
                        let mut names_changed = false;
                        for path in all {
                            let path = self.absolute(path);
                            names_changed |= missing::defines_names(&path);
                            if self.disk_changed(&path) {
                                paths.insert(path);
                            }
                        }
                        if names_changed {
                            self.live.clear();
                            paths.extend(self.blade_published.iter().cloned());
                        }
                    }
                }
                Event::VcsChanged(repo) => {
                    self.forget_everything();
                    paths.insert(repo.clone());
                }
                Event::EditorFocused(Some(path)) => {
                    self.hub_tab_focused(path);
                    if let Some((project, root)) = self.laravel_project_fast(path) {
                        self.show_status(&project, &root);
                        if !spawned {
                            spawned |= self.sync_helpers(&project);
                        }
                        if !spawned && started.elapsed() < std::time::Duration::from_millis(15) {
                            spawned |= self.sync_mcp(&project);
                        }
                        if !spawned && started.elapsed() < std::time::Duration::from_millis(15) {
                            let _ = self.sync_hub_files(&project, false);
                        }
                        if !spawned && started.elapsed() < std::time::Duration::from_millis(20) {
                            self.index_in_background(path, deadline);
                        }
                    }
                }
                _ => {}
            }
        }
        let roots: Vec<String> = self
            .projects
            .iter()
            .filter(|(_, laravel)| **laravel)
            .map(|(root, _)| root.clone())
            .collect();
        for root in roots {
            if let Some((project, root)) = self.laravel_project_fast(&root) {
                paths.extend(self.unreported_changes(&project, &root));
            }
        }
        for path in paths {
            let budget = deadline.saturating_duration_since(std::time::Instant::now());
            if !spawned
                && !budget.is_zero()
                && let Some((project, root)) = self.laravel_project_fast(&path)
            {
                self.warm_up(&project, &root, budget);
            }
            self.publish(&path);
        }
    }
}

impl InlayHints for Laravel {
    fn inlay_hints(&mut self, doc: &Document, range: Range) -> Vec<InlayHint> {
        self.inlay_hints_at(doc, range)
    }
}

impl HoverProvider for Laravel {
    fn hover(&mut self, doc: &Document, at: Position) -> Option<Hover> {
        self.hover_at(doc, at)
    }
}

impl openidea_plugin::syntax::SyntaxProvider for Laravel {
    fn highlights(&mut self, _language: &str, text: &str) -> Vec<openidea_plugin::syntax::Token> {
        blade_syntax::highlights(text)
    }

    fn outline(&mut self, _language: &str, text: &str) -> Vec<openidea_plugin::syntax::Symbol> {
        blade_syntax::outline(text)
    }

    fn folding(&mut self, _language: &str, text: &str) -> Vec<openidea_plugin::syntax::Fold> {
        blade_syntax::folding(text)
    }
}

#[cfg(not(target_arch = "wasm32"))]
const _: fn() -> Laravel = <Laravel as Default>::default;

#[cfg(target_arch = "wasm32")]
const _: () = {
    use openidea_plugin::syntax_bindings::exports::openidea::plugin::syntax_provider as syntax;

    struct Component;
    openidea_plugin::__plugin_exports!(Laravel, Component, openidea_plugin::bindings);
    openidea_plugin::__providers_exports!(Laravel, Component);
    openidea_plugin::__views_exports!(Laravel, Component);
    openidea_plugin::__indexing_exports!(Laravel, Component);
    openidea_plugin::__hover_exports!(Laravel, Component);
    openidea_plugin::__inlay_hints_exports!(Laravel, Component);
    openidea_plugin::__file_actions_exports!(Laravel, Component);

    impl syntax::Guest for Component {
        fn highlights(language: String, text: String) -> Vec<syntax::Token> {
            openidea_plugin::__rt::highlights::<Laravel>(&language, &text)
        }

        fn outline(language: String, text: String) -> Vec<syntax::Symbol> {
            openidea_plugin::__rt::outline::<Laravel>(&language, &text)
        }

        fn folding(language: String, text: String) -> Vec<syntax::Fold> {
            openidea_plugin::__rt::folding::<Laravel>(&language, &text)
        }
    }

    openidea_plugin::bindings::__export_plugin_world!(Component with_types_in openidea_plugin::bindings);
    openidea_plugin::syntax_bindings::__export_syntax_world!(Component with_types_in openidea_plugin::syntax_bindings);
};

#[cfg(test)]
mod tests {
    use super::*;
    use openidea_plugin::Plugin;
    use openidea_plugin::mock::MockHost;

    const ROUTES: &str = "<?php\nRoute::get('/', fn () => view('welcome'))->name('home');\nRoute::name('admin.')->group(function () {\n    Route::get('/users', UsersController::class)->name('users.index');\n    Route::post('/users', [UsersController::class, 'store'])->middleware('auth:web');\n});\n";
    const CONTROLLER: &str = "<?php\nclass UsersController\n{\n    public function __invoke()\n    {\n        return view('users.index', ['title' => config('app.name')]);\n    }\n\n    public function store() {}\n}\n";
    const USER: &str = "<?php\nclass User extends Authenticatable\n{\n    protected $fillable = ['name', ''];\n\n    public function posts(): HasMany\n    {\n        return $this->hasMany(Post::class);\n    }\n}\n";
    const POST: &str = "<?php\nclass Post extends Model\n{\n    public function author(): BelongsTo { return $this->belongsTo(User::class); }\n}\n";
    const MIGRATION: &str = "<?php\nreturn new class extends Migration {\n    public function up(): void {\n        Schema::create('users', function (Blueprint $table) {\n            $table->id();\n            $table->string('name');\n            $table->string('email')->unique();\n        });\n        Schema::create('posts', function (Blueprint $table) {\n            $table->id();\n            $table->string('title');\n        });\n    }\n};\n";

    fn setup() -> MockHost {
        let host = MockHost::install();
        host.add_file("artisan", "#!/usr/bin/env php\n");
        host.add_file(
            "composer.json",
            "{\"require\": {\"laravel/framework\": \"^12.0\"}}",
        );
        host.add_file("composer.lock", "{\"packages\": [{\n  \"name\": \"laravel/framework\",\n  \"version\": \"v12.3.0\"\n}]}");
        host.add_file("config/app.php", "<?php\nreturn [\n    'name' => env('APP_NAME', 'Laravel'),\n    'env' => 'local',\n];\n");
        host.add_file("config/filesystems.php", "<?php\nreturn ['disks' => ['local' => ['driver' => 'local'], 's3' => ['driver' => 's3']]];\n");
        host.add_file("config/auth.php", "<?php\nreturn ['guards' => ['web' => ['driver' => 'session'], 'api' => ['driver' => 'sanctum']]];\n");
        host.add_file("routes/web.php", ROUTES);
        host.add_file(
            "resources/views/welcome.blade.php",
            "<h1>{{ __('Welcome') }}</h1>\n@include('partials.missing')\n",
        );
        host.add_file(
            "resources/views/users/index.blade.php",
            "@extends('layouts.app')\n<a href=\"{{ route('admin.users.index') }}\">x</a>\n",
        );
        host.add_file(
            "resources/views/layouts/app.blade.php",
            "@yield('content')\n",
        );
        host.add_file(
            "resources/views/components/alert.blade.php",
            "<div></div>\n",
        );
        host.add_file(".env.example", "APP_NAME=Laravel\n");
        host.add_file("app/Http/Controllers/UsersController.php", CONTROLLER);
        host.add_file("app/Models/User.php", USER);
        host.add_file("app/Models/Post.php", POST);
        host.add_file(
            "database/migrations/2024_01_01_000000_create_tables.php",
            MIGRATION,
        );
        host.add_file("lang/en.json", "{\n    \"Hello\": \"Hello\"\n}\n");
        host
    }

    fn doc(path: &str, text: &str) -> Document {
        Document {
            path: format!("/project/{path}"),
            language: "php".into(),
            version: 1,
            text: text.into(),
        }
    }

    fn at(text: &str, needle: &str, plus: usize) -> Position {
        position(text, text.find(needle).unwrap() + plus)
    }

    #[test]
    fn inspections_report_and_fix_query_mistakes() {
        let _host = setup();
        let mut plugin = Laravel::default();
        let text = "<?php\nclass A\n{\n    public function index()\n    {\n        $users = User::where('emial', 'x')->get();\n        foreach ($users as $user) {\n            echo $user->posts->count();\n        }\n        User::create(['name' => 'a', 'email' => 'b']);\n        return env('APP_NAME');\n    }\n}\n";
        let d = doc("app/Http/Controllers/A.php", text);
        let codes: Vec<String> = plugin
            .inspect(&d.path, text)
            .into_iter()
            .filter_map(|x| x.code)
            .collect();
        assert_eq!(
            codes,
            [
                "laravel.unknown-column",
                "laravel.n-plus-one",
                "laravel.not-fillable",
                "laravel.env-outside-config"
            ]
        );
        let titles = |needle: &str, plus: usize, plugin: &mut Laravel| -> Vec<String> {
            let p = at(text, needle, plus);
            plugin
                .code_actions(&d, Range { start: p, end: p })
                .into_iter()
                .map(|a| a.title)
                .collect()
        };
        assert_eq!(titles("emial", 1, &mut plugin), ["Change to 'email'"]);
        assert_eq!(
            titles("$user->posts", 8, &mut plugin),
            ["Eager load 'posts' with with('posts')"]
        );
        assert_eq!(
            titles("'email' =>", 2, &mut plugin),
            ["Add 'email' to $fillable of User"]
        );
        assert_eq!(
            titles("env(", 1, &mut plugin),
            ["Replace with config('app.name')"]
        );
        let p = at(text, "'email' =>", 2);
        let fix = plugin
            .code_actions(&d, Range { start: p, end: p })
            .remove(0);
        assert_eq!(fix.edits[0].0, "/project/app/Models/User.php");
        assert_eq!(fix.edits[0].1[0].text, ", 'email'");

        _host.add_file(
            "config/features.php",
            "<?php\nreturn ['debug' => (bool) env('APP_DEBUG', false)];\n",
        );
        let mut fresh = Laravel::default();
        let cast = "<?php\n$debug = env('APP_DEBUG');\n";
        let cd = doc("app/Support/Flags.php", cast);
        let p = at(cast, "env(", 1);
        let titles: Vec<String> = fresh
            .code_actions(&cd, Range { start: p, end: p })
            .into_iter()
            .map(|a| a.title)
            .collect();
        assert_eq!(titles, ["Replace with config('features.debug')"]);
    }

    fn refactor(plugin: &mut Laravel, d: &Document, needle: &str, plus: usize) -> Vec<CodeAction> {
        let p = at(&d.text, needle, plus);
        plugin
            .code_actions(d, Range { start: p, end: p })
            .into_iter()
            .filter(|a| a.kind.as_deref() == Some("refactor"))
            .collect()
    }

    fn edited_files(action: &CodeAction) -> Vec<(String, Vec<String>)> {
        action
            .edits
            .iter()
            .map(|(p, e)| {
                (
                    p.trim_start_matches("/project/").to_owned(),
                    e.iter().map(|t| t.text.clone()).collect(),
                )
            })
            .collect()
    }

    #[test]
    fn renaming_a_route_updates_its_usages_before_and_after_saving() {
        let host = setup();
        let mut plugin = Laravel::default();
        let edited = ROUTES.replace("name('users.index')", "name('users.list')");
        let d = doc("routes/web.php", &edited);
        let actions = refactor(&mut plugin, &d, "users.list", 3);
        assert_eq!(
            actions.iter().map(|a| a.title.as_str()).collect::<Vec<_>>(),
            ["Rename route 'admin.users.index' to 'admin.users.list' in every usage"]
        );
        let resolved = plugin.resolve_code_action(&d, actions[0].clone()).unwrap();
        assert_eq!(
            edited_files(&resolved),
            [(
                "resources/views/users/index.blade.php".to_owned(),
                vec!["admin.users.list".to_owned()]
            )]
        );

        let mut open = Laravel::default();
        open.line_markers(&doc("routes/web.php", ROUTES));
        host.add_file("routes/web.php", &edited);
        let actions = refactor(&mut open, &d, "users.list", 3);
        assert_eq!(
            actions.len(),
            1,
            "the IDE reads the edited buffer: {actions:?}"
        );
        host.add_file("routes/web.php", ROUTES);

        let mut saved = Laravel::default();
        saved.handle_events(
            &[Event::FileOpened("/project/routes/web.php".into())],
            &host.invocation(),
        );
        host.add_file("routes/web.php", &edited);
        saved.handle_events(
            &[Event::FileSaved("/project/routes/web.php".into())],
            &host.invocation(),
        );
        let actions = refactor(&mut saved, &d, "users.list", 3);
        assert_eq!(actions.len(), 1, "{actions:?}");
        assert!(
            actions[0]
                .title
                .contains("'admin.users.index' to 'admin.users.list'")
        );
    }

    #[test]
    fn the_artisan_list_picks_up_a_new_command() {
        use openidea_plugin::views::{ViewEvent, Views};
        let host = setup();
        let mut plugin = Laravel::default();
        let names = |plugin: &mut Laravel| {
            plugin
                .handle(
                    "hub",
                    ViewEvent::Message(r#"{"type":"init","instance":"t"}"#.into()),
                    &host.invocation(),
                )
                .unwrap();
            let (_, message) = host.view_messages().pop().unwrap();
            let message: serde_json::Value = serde_json::from_str(&message).unwrap();
            message["commands"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|c| c["name"].as_str().map(str::to_owned))
                .collect::<Vec<_>>()
        };
        assert!(!names(&mut plugin).contains(&"shop:sync".to_owned()));
        host.add_file(
            "app/Console/Commands/SyncShop.php",
            "<?php\nnamespace App\\Console\\Commands;\n\nuse Illuminate\\Console\\Command;\n\nclass SyncShop extends Command\n{\n    protected $signature = 'shop:sync';\n}\n",
        );
        assert!(!names(&mut plugin).contains(&"shop:sync".to_owned()));
        plugin.handle_events(
            &[Event::FilesChanged(openidea_plugin::FilesChanged {
                created: vec!["/project/app/Console/Commands/SyncShop.php".into()],
                modified: Vec::new(),
                removed: Vec::new(),
            })],
            &host.invocation(),
        );
        assert!(names(&mut plugin).contains(&"shop:sync".to_owned()));
    }

    #[test]
    fn renaming_a_route_is_offered_when_the_watcher_reports_the_save_first() {
        let host = setup();
        let mut plugin = Laravel::default();
        let changed = |path: &str| {
            Event::FilesChanged(openidea_plugin::FilesChanged {
                created: Vec::new(),
                modified: vec![path.into()],
                removed: Vec::new(),
            })
        };
        plugin.handle_events(
            &[Event::FileOpened("/project/routes/web.php".into())],
            &host.invocation(),
        );
        let edited = ROUTES.replace("name('users.index')", "name('users.list')");
        host.add_file("routes/web.php", &edited);
        plugin.handle_events(&[changed("/project/routes/web.php")], &host.invocation());
        plugin.handle_events(
            &[Event::FileSaved("/project/routes/web.php".into())],
            &host.invocation(),
        );
        let d = doc("routes/web.php", &edited);
        let actions = refactor(&mut plugin, &d, "users.list", 3);
        assert_eq!(
            actions.iter().map(|a| a.title.as_str()).collect::<Vec<_>>(),
            ["Rename route 'admin.users.index' to 'admin.users.list' in every usage"]
        );

        let again = ROUTES.replace("name('users.index')", "name('users.all')");
        host.add_file("routes/web.php", &again);
        plugin.handle_events(&[changed("/project/routes/web.php")], &host.invocation());
        let d = doc("routes/web.php", &again);
        let actions = refactor(&mut plugin, &d, "users.all", 3);
        assert_eq!(
            actions.iter().map(|a| a.title.as_str()).collect::<Vec<_>>(),
            ["Rename route 'admin.users.index' to 'admin.users.all' in every usage"]
        );

        host.add_file("routes/web.php", ROUTES);
        plugin.handle_events(&[changed("/project/routes/web.php")], &host.invocation());
        let d = doc("routes/web.php", ROUTES);
        assert!(refactor(&mut plugin, &d, "users.index", 3).is_empty());
    }

    #[test]
    fn renaming_a_translation_key_updates_usages_and_other_locales() {
        let host = setup();
        host.add_file("lang/pt.json", "{\n    \"Hello\": \"Olá\"\n}\n");
        host.add_file(
            "resources/views/greet.blade.php",
            "<p>{{ __('Hello') }}</p>\n",
        );
        let mut plugin = Laravel::default();
        let d = Document {
            path: "/project/lang/en.json".into(),
            language: "json".into(),
            version: 1,
            text: "{\n    \"Hi there\": \"Hello\"\n}\n".into(),
        };
        let actions = refactor(&mut plugin, &d, "Hi there", 2);
        assert_eq!(
            actions[0].title,
            "Rename translation 'Hello' to 'Hi there' in every locale and usage"
        );
        let mut files = edited_files(&plugin.resolve_code_action(&d, actions[0].clone()).unwrap());
        files.sort();
        assert_eq!(
            files,
            [
                ("lang/pt.json".to_owned(), vec!["Hi there".to_owned()]),
                (
                    "resources/views/greet.blade.php".to_owned(),
                    vec!["Hi there".to_owned()]
                )
            ]
        );
    }

    #[test]
    fn extracting_a_form_request_creates_the_class_and_rewrites_the_controller() {
        let host = setup().with_capabilities(&["project.read", "editor.read", "process:php"]);
        let runs = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let sink = runs.clone();
        host.on_process("php", move |args, stdin| {
            sink.borrow_mut()
                .push((args.to_vec(), stdin.unwrap_or_default().to_owned()));
            Ok(openidea_plugin::ProcessOutput {
                status: Some(0),
                stdout: "ok\n".into(),
                stderr: String::new(),
            })
        });
        let mut plugin = Laravel::default();
        let text = "<?php\nnamespace App\\Http\\Controllers;\n\nuse Illuminate\\Http\\Request;\n\nclass OrderController\n{\n    public function store(Request $request)\n    {\n        $data = $request->validate(['total' => 'required']);\n        return $data;\n    }\n}\n";
        let d = doc("app/Http/Controllers/OrderController.php", text);
        let action = refactor(&mut plugin, &d, "validate", 2).remove(0);
        assert_eq!(
            action.title,
            "Extract the validation into a Form Request (StoreOrderRequest)"
        );
        let resolved = plugin.resolve_code_action(&d, action).unwrap();
        let runs = runs.borrow();
        assert_eq!(runs.len(), 1);
        assert_eq!(
            runs[0].0.last().map(String::as_str),
            Some("app/Http/Requests/StoreOrderRequest.php")
        );
        assert!(
            runs[0]
                .1
                .contains("class StoreOrderRequest extends FormRequest")
        );
        let texts: Vec<String> = resolved.edits[0].1.iter().map(|e| e.text.clone()).collect();
        assert_eq!(
            texts,
            [
                "$request->validated()",
                "StoreOrderRequest",
                "use App\\Http\\Requests\\StoreOrderRequest;"
            ]
        );
    }

    #[test]
    fn a_controller_method_offers_a_feature_test_for_its_routes() {
        use openidea_plugin::file_actions::{FileActions, FileOperation};
        let host = setup().with_capabilities(&["project.read", "editor.read", "process:php"]);
        host.add_file(
            "routes/web.php",
            "<?php\nuse App\\Http\\Controllers\\ProductController;\nRoute::post('/products', [ProductController::class, 'store'])->name('products.store');\nRoute::resource('products', ProductController::class)->only(['update']);\n",
        );
        let runs = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let sink = runs.clone();
        host.on_process("php", move |args, stdin| {
            sink.borrow_mut()
                .push((args.to_vec(), stdin.unwrap_or_default().to_owned()));
            Ok(openidea_plugin::ProcessOutput {
                status: Some(0),
                stdout: "[]".into(),
                stderr: String::new(),
            })
        });
        let mut plugin = Laravel::default();
        let text = "<?php\nnamespace App\\Http\\Controllers;\n\nclass ProductController\n{\n    public function store()\n    {\n        return 1;\n    }\n\n    public function update()\n    {\n        return 2;\n    }\n\n    private function helper()\n    {\n    }\n}\n";
        let d = doc("app/Http/Controllers/ProductController.php", text);
        let actions = |plugin: &mut Laravel, needle: &str| {
            let p = at(text, needle, 0);
            plugin.file_actions(&d, Range { start: p, end: p })
        };
        let titles = |plugin: &mut Laravel, needle: &str| -> Vec<String> {
            actions(plugin, needle)
                .into_iter()
                .map(|a| a.title)
                .collect()
        };
        assert_eq!(
            titles(&mut plugin, "public function store"),
            ["Generate a feature test for POST /products (tests/Feature/ProductStoreTest.php)"]
        );
        assert_eq!(
            titles(&mut plugin, "public function update"),
            [
                "Generate a feature test for PUT /products/{product} (tests/Feature/ProductUpdateTest.php)"
            ]
        );
        assert!(titles(&mut plugin, "return 1").is_empty());
        assert!(titles(&mut plugin, "private function helper").is_empty());
        assert!(
            refactor(&mut plugin, &d, "public function store", 0)
                .iter()
                .all(|a| !a.title.contains("feature test")),
            "offered once, as a file action"
        );

        let action = actions(&mut plugin, "public function store").remove(0);
        let resolved = plugin.resolve_file_action(&d, action).unwrap();
        assert_eq!(
            resolved.open.as_deref(),
            Some("tests/Feature/ProductStoreTest.php")
        );
        let [
            FileOperation::Create {
                path,
                text: content,
                overwrite: false,
            },
        ] = resolved.operations.as_slice()
        else {
            panic!("one create operation: {:?}", resolved.operations);
        };
        assert_eq!(path, "tests/Feature/ProductStoreTest.php");
        assert!(content.contains("class ProductStoreTest extends TestCase"));
        assert!(content.contains("route('products.store')"));
        assert!(
            runs.borrow()
                .iter()
                .all(|(args, _)| !args.iter().any(|a| a.contains("ProductStoreTest"))),
            "the IDE writes the file, not PHP"
        );

        host.add_file("tests/Feature/ProductStoreTest.php", "<?php\n");
        let open = actions(&mut plugin, "public function store").remove(0);
        assert_eq!(
            open.title,
            "Open the feature test (tests/Feature/ProductStoreTest.php)"
        );
        let resolved = plugin.resolve_file_action(&d, open).unwrap();
        assert!(resolved.operations.is_empty());
        assert_eq!(
            resolved.open.as_deref(),
            Some("tests/Feature/ProductStoreTest.php")
        );

        host.open_editor(
            "/project/app/Http/Controllers/ProductController.php",
            "php",
            text,
            &[(10, 8, 10, 8)],
        );
        let said = plugin
            .run_command("generate-test", &host.invocation(), None)
            .unwrap();
        assert_eq!(
            said.as_deref(),
            Some("Created tests/Feature/ProductUpdateTest.php")
        );
        assert_eq!(
            host.opened_locations()
                .into_iter()
                .map(|(p, _, _)| p.trim_start_matches("/project/").to_owned())
                .collect::<Vec<_>>(),
            ["tests/Feature/ProductUpdateTest.php"]
        );
        host.open_editor(
            "/project/app/Http/Controllers/ProductController.php",
            "php",
            text,
            &[(7, 8, 7, 8)],
        );
        assert!(
            plugin
                .run_command("generate-test", &host.invocation(), None)
                .is_err()
        );
    }

    #[test]
    fn a_moved_view_is_fixed_in_one_place_or_everywhere() {
        let host = setup();
        host.add_file(
            "resources/views/shop/orders/index.blade.php",
            "<div></div>\n",
        );
        host.add_file(
            "app/Http/Controllers/OrdersController.php",
            "<?php\nclass OrdersController\n{\n    public function index() { return view('orders.index'); }\n}\n",
        );
        let mut plugin = Laravel::default();
        let text =
            "<?php\nclass A\n{\n    public function show() { return view('orders.index'); }\n}\n";
        let d = doc("app/Http/Controllers/A.php", text);
        let p = at(text, "orders.index", 2);
        let actions = plugin.code_actions(&d, Range { start: p, end: p });
        let titles: Vec<&str> = actions.iter().map(|a| a.title.as_str()).collect();
        assert_eq!(
            titles,
            [
                "Change to 'shop.orders.index'",
                "Change every usage of view 'orders.index' to 'shop.orders.index'"
            ]
        );
        assert_eq!(actions[0].edits[0].1[0].text, "shop.orders.index");
        let mut files = edited_files(&plugin.resolve_code_action(&d, actions[1].clone()).unwrap());
        files.sort();
        assert_eq!(
            files.iter().map(|(p, _)| p.as_str()).collect::<Vec<_>>(),
            [
                "app/Http/Controllers/A.php",
                "app/Http/Controllers/OrdersController.php"
            ]
        );
    }

    #[test]
    fn env_files_get_each_others_missing_keys() {
        let host = setup();
        host.add_file(".env", "APP_NAME=Shop\nSTRIPE_SECRET=sk_live_x\n");
        let mut plugin = Laravel::default();
        plugin.handle_events(
            &[Event::FileSaved("/project/.env".into())],
            &host.invocation(),
        );
        let published = host.diagnostics();
        let env: Vec<&str> = published["/project/.env"]
            .iter()
            .map(|d| d.message.as_str())
            .collect();
        assert_eq!(
            env,
            ["STRIPE_SECRET is missing from .env.example, so new checkouts won't know about it"]
        );
        assert!(
            published
                .get("/project/.env.example")
                .is_none_or(|d| d.is_empty())
        );
    }

    fn labels(items: &[CompletionItem]) -> Vec<&str> {
        items.iter().map(|i| i.label.as_str()).collect()
    }

    fn members_only(items: &[CompletionItem]) -> Vec<&str> {
        items
            .iter()
            .filter(|i| i.kind != Some(openidea_plugin::providers::CompletionKind::Snippet))
            .map(|i| i.label.as_str())
            .collect()
    }

    #[test]
    fn completes_route_names_inside_route_calls() {
        let _host = setup();
        let text = "<?php\nreturn redirect()->route('adm');\n";
        let items =
            Laravel::default().completion(&doc("app/X.php", text), at(text, "adm'", 3), None);
        assert_eq!(labels(&items), ["admin.users.index"]);
        assert_eq!(items[0].detail.as_deref(), Some("GET /users"));
        assert_eq!(
            items[0].replace,
            Some(Range::new(at(text, "adm'", 0), at(text, "adm'", 3)))
        );
    }

    #[test]
    fn completes_and_navigates_model_members() {
        use openidea_plugin::providers::CompletionKind;
        let host = setup();
        host.add_file(
            "app/Models/Order.php",
            "<?php\nnamespace App\\Models;\n\nclass Order extends Model\n{\n    public function user()\n    {\n        return $this->belongsTo(User::class);\n    }\n\n    public function lines()\n    {\n        return $this->hasMany(Post::class);\n    }\n\n    public function scopePaid($query) {}\n}\n",
        );
        let mut plugin = Laravel::default();
        let text = "<?php\nclass OrderController\n{\n    public function store(Request $request)\n    {\n        $order = Order::create(['user_id' => 1]);\n        $order->\n        $order->user->na\n        foreach ($order->lines as $line) {\n            $line->\n        }\n        $order->lines->\n    }\n}\n";
        let d = doc("app/Http/Controllers/OrderController.php", text);
        let order = plugin.completion(&d, at(text, "$order->\n", 8), None);
        let labels_of =
            |items: &[CompletionItem]| items.iter().map(|i| i.label.clone()).collect::<Vec<_>>();
        let order_labels = labels_of(&order);
        assert!(
            order_labels.contains(&"user".to_owned()) && order_labels.contains(&"lines".to_owned()),
            "{order_labels:?}"
        );
        let user = order.iter().find(|i| i.label == "user").unwrap();
        assert_eq!(user.detail.as_deref(), Some("belongsTo → User"));
        assert_eq!(user.kind, Some(CompletionKind::Class));
        let names = plugin.completion(&d, at(text, "user->na", 8), None);
        assert_eq!(labels_of(&names), ["name"]);
        assert_eq!(names[0].kind, Some(CompletionKind::Field));
        let line = plugin.completion(&d, at(text, "$line->\n", 7), None);
        assert!(
            labels_of(&line).contains(&"title".to_owned()),
            "{:?}",
            labels_of(&line)
        );
        let collection = plugin.completion(&d, at(text, "$order->lines->", 15), None);
        let first = collection.iter().find(|i| i.label == "first").unwrap();
        assert_eq!(first.insert_text, "first($0)");
        assert!(
            first
                .detail
                .as_deref()
                .is_some_and(|d| d.ends_with("?Post")),
            "{:?}",
            first.detail
        );
        assert!(!labels_of(&collection).contains(&"title".to_owned()));
        for (code, expected, absent) in [
            ("$order->lines()->", "createMany", "attach"),
            ("$order->user()->", "associate", "createMany"),
            ("$order->lines->first()->", "title", "first"),
            ("$order->lines()->get()->", "pluck", "title"),
            (
                "$order->lines()->where('a', 1)->latest()->",
                "paginate",
                "title",
            ),
            (
                "$order->lines()->where(fn ($q) => $q->x())->first()->",
                "title",
                "first",
            ),
            ("Order::", "paid", "user_id"),
            ("Order::paid()->", "where", "user"),
            ("Order::where('status', 'x')->first()->", "user", "paid"),
            ("Order::query()->paid()->get()->", "pluck", "user"),
        ] {
            let probe = text.replace("        $order->lines->\n", &format!("        {code}\n"));
            let found = plugin.completion(
                &doc("app/Http/Controllers/OrderController.php", &probe),
                at(&probe, code, code.len()),
                None,
            );
            let found = labels_of(&found);
            assert!(
                found.contains(&expected.to_owned()) && !found.contains(&absent.to_owned()),
                "{code}: {found:?}"
            );
        }

        let found = plugin.definition(&d, at(text, "user->na", 2));
        assert_eq!(found.len(), 1);
        assert!(found[0].path.ends_with("app/Models/User.php"), "{found:?}");
        let named = text.replace(
            "user->na
",
            "user->name;
",
        );
        let found = plugin.definition(
            &doc("app/Http/Controllers/OrderController.php", &named),
            at(&named, "user->name;", 8),
        );
        assert!(
            found
                .first()
                .is_some_and(|l| l.path.contains("database/migrations")),
            "{found:?}"
        );
    }

    #[test]
    fn cast_columns_complete_the_members_of_their_enum_or_class() {
        let host = setup();
        host.add_file(
            "app/Models/Invoice.php",
            "<?php\nnamespace App\\Models;\n\nuse App\\Casts\\AsMoney;\nuse App\\Enums\\InvoiceStatus;\n\nclass Invoice extends Model\n{\n    protected function casts(): array\n    {\n        return ['status' => InvoiceStatus::class, 'total' => AsMoney::class];\n    }\n}\n",
        );
        host.add_file(
            "app/Enums/InvoiceStatus.php",
            "<?php\nnamespace App\\Enums;\n\nuse App\\Concerns\\HasLabel;\n\nenum InvoiceStatus: string\n{\n    use HasLabel;\n\n    case Paid = 'paid';\n\n    public function color(): string\n    {\n        return 'green';\n    }\n\n    public static function fallback(): self\n    {\n        return self::Paid;\n    }\n}\n",
        );
        host.add_file(
            "app/Concerns/HasLabel.php",
            "<?php\nnamespace App\\Concerns;\n\ntrait HasLabel\n{\n    public function label(): string\n    {\n        return ucfirst($this->value);\n    }\n}\n",
        );
        host.add_file(
            "app/Casts/AsMoney.php",
            "<?php\nnamespace App\\Casts;\n\nuse App\\Support\\Money;\n\nclass AsMoney implements CastsAttributes\n{\n    public function get($model, string $key, mixed $value, array $attributes): Money\n    {\n        return new Money($value);\n    }\n}\n",
        );
        host.add_file(
            "app/Support/Money.php",
            "<?php\nnamespace App\\Support;\n\nfinal class Money\n{\n    public function __construct(public readonly int $cents) {}\n\n    public function format(): string\n    {\n        return '';\n    }\n}\n",
        );
        let mut plugin = Laravel::default();
        let text = "<?php\nclass InvoiceController\n{\n    public function show(Invoice $invoice)\n    {\n        $invoice->status->\n        $invoice->total->\n    }\n}\n";
        let d = doc("app/Http/Controllers/InvoiceController.php", text);
        let status = plugin.completion(&d, at(text, "status->\n", 8), None);
        let status = labels(&status);
        assert!(
            ["name", "value", "color", "label"]
                .iter()
                .all(|l| status.contains(l))
                && !status.contains(&"fallback"),
            "{status:?}"
        );
        let total = plugin.completion(&d, at(text, "total->\n", 7), None);
        let total = labels(&total);
        assert!(
            total.contains(&"cents") && total.contains(&"format"),
            "{total:?}"
        );
    }

    #[test]
    fn casts_lead_to_their_enum_or_result_class() {
        let host = setup();
        host.add_file(
            "app/Models/Invoice.php",
            "<?php\nnamespace App\\Models;\n\nuse App\\Casts\\AsMoney;\nuse App\\Casts\\Plain;\nuse App\\Enums\\InvoiceStatus;\n\nclass Invoice extends Model\n{\n    protected function casts(): array\n    {\n        return ['status' => InvoiceStatus::class, 'total' => AsMoney::class, 'rate' => Plain::class, 'paid_at' => 'datetime'];\n    }\n}\n",
        );
        host.add_file(
            "app/Enums/InvoiceStatus.php",
            "<?php\nnamespace App\\Enums;\n\nenum InvoiceStatus: string\n{\n    case Paid = 'paid';\n}\n",
        );
        host.add_file(
            "app/Casts/AsMoney.php",
            "<?php\nnamespace App\\Casts;\n\nuse App\\Support\\Money;\n\nclass AsMoney implements CastsAttributes\n{\n    public function get($model, string $key, mixed $value, array $attributes): ?Money\n    {\n        return new Money($value);\n    }\n}\n",
        );
        host.add_file(
            "app/Support/Money.php",
            "<?php\nnamespace App\\Support;\n\ninterface Money\n{\n}\n",
        );
        host.add_file(
            "app/Casts/Plain.php",
            "<?php\nnamespace App\\Casts;\n\nclass Plain implements CastsAttributes\n{\n    public function get($model, string $key, mixed $value, array $attributes): float\n    {\n        return $value / 100;\n    }\n}\n",
        );
        host.add_file(
            "database/migrations/2024_02_01_000000_create_invoices_table.php",
            "<?php\nreturn new class extends Migration {\n    public function up(): void {\n        Schema::create('invoices', function (Blueprint $table) {\n            $table->id();\n            $table->string('status');\n            $table->integer('total');\n            $table->integer('rate');\n            $table->timestamp('paid_at');\n        });\n    }\n};\n",
        );
        let mut plugin = Laravel::default();
        let text = "<?php\nclass C\n{\n    public function show(Invoice $invoice)\n    {\n        $invoice->status;\n        $invoice->total;\n        $invoice->rate;\n        $invoice->paid_at;\n        $invoice->\n    }\n}\n";
        let d = doc("app/Http/Controllers/C.php", text);
        let go = |plugin: &mut Laravel, needle: &str| {
            plugin
                .definition(&d, at(text, needle, 11))
                .first()
                .map(|l| {
                    (
                        l.path.rsplit('/').next().unwrap_or_default().to_owned(),
                        l.range.start.line,
                    )
                })
        };
        assert_eq!(
            go(&mut plugin, "$invoice->status"),
            Some(("InvoiceStatus.php".into(), 3))
        );
        assert_eq!(
            go(&mut plugin, "$invoice->total"),
            Some(("Money.php".into(), 3))
        );
        assert_eq!(
            go(&mut plugin, "$invoice->rate;"),
            Some(("Plain.php".into(), 3))
        );
        let migration = go(&mut plugin, "$invoice->paid_at");
        assert!(migration.is_some_and(|(p, _)| p.contains("create_invoices_table")));

        let items = plugin.completion(&d, at(text, "$invoice->\n", 10), None);
        let detail = |label: &str| {
            items
                .iter()
                .find(|i| i.label == label)
                .and_then(|i| i.detail.clone())
        };
        assert_eq!(detail("status").as_deref(), Some("string → InvoiceStatus"));
        assert_eq!(detail("total").as_deref(), Some("integer → Money"));
        assert_eq!(detail("rate").as_deref(), Some("integer → float"));
        assert_eq!(
            detail("paid_at").as_deref(),
            Some("timestamp → Carbon|null")
        );
    }

    #[test]
    fn completes_pivot_attributes() {
        let host = setup();
        host.add_file(
            "app/Models/Team.php",
            "<?php\nnamespace App\\Models;\n\nclass Team extends Model\n{\n    public function members()\n    {\n        return $this->belongsToMany(User::class)->withPivot('role')->withTimestamps();\n    }\n\n    public function subscribers()\n    {\n        return $this->belongsToMany(User::class, 'subscriptions')->as('subscription')->withPivot('plan');\n    }\n}\n",
        );
        let mut plugin = Laravel::default();
        let text = "<?php\nforeach ($team->members as $user) {\n    echo $user->pivot->ro;\n}\n";
        let items = plugin.completion(&doc("app/X.php", text), at(text, "pivot->ro", 9), None);
        assert_eq!(labels(&items), ["role"]);
        assert_eq!(items[0].detail.as_deref(), Some("pivot of Team::members()"));
        let text = "@foreach ($team->subscribers as $u)\n{{ $u->subscription?-> }}\n@endforeach\n";
        let items = plugin.completion(
            &doc("resources/views/x.blade.php", text),
            at(text, "?-> ", 3),
            None,
        );
        assert_eq!(labels(&items), ["team_id", "user_id", "plan"]);
        let text = "<?php\n$this->pivot->x;\n$a->b;\n";
        assert!(
            plugin
                .completion(&doc("app/X.php", text), at(text, "->b", 3), None)
                .is_empty()
        );
    }

    #[test]
    fn completes_and_navigates_folio_pages() {
        let host = setup();
        host.add_file(
            "app/Providers/FolioServiceProvider.php",
            "<?php\nFolio::path(resource_path('views/pages'))->middleware([]);\n",
        );
        host.add_file(
            "resources/views/pages/users/[User].blade.php",
            "<?php\nuse function Laravel\\Folio\\name;\n\nname('users.show');\n?>\n<h1>{{ $user->name }}</h1>\n",
        );
        host.add_file("resources/views/pages/about.blade.php", "<h1>About</h1>\n");
        let text = "<?php\nreturn to_route('users.');\n";
        let mut plugin = Laravel::default();
        let items = plugin.completion(&doc("app/X.php", text), at(text, "users.'", 6), None);
        let page = items
            .iter()
            .find(|i| i.label == "users.show")
            .expect("the page");
        assert_eq!(page.detail.as_deref(), Some("GET /users/{user}"));
        let found = plugin.definition(
            &doc("app/X.php", "<?php\nreturn to_route('users.show');\n"),
            at("<?php\nreturn to_route('users.show');\n", "users.show", 2),
        );
        assert_eq!(found.len(), 1);
        assert!(found[0].path.ends_with("pages/users/[User].blade.php"));
        assert_eq!(found[0].range.start.line, 3);
    }

    #[test]
    fn completes_config_keys_views_and_config_values() {
        let _host = setup();
        let text = "<?php\nconfig('app.');\nview('');\nStorage::disk('');\nauth('');\n";
        let mut plugin = Laravel::default();
        let config = plugin.completion(&doc("app/X.php", text), at(text, "app.'", 4), None);
        let pairs: Vec<_> = config
            .iter()
            .map(|i| (i.label.as_str(), i.detail.as_deref()))
            .collect();
        assert_eq!(
            pairs,
            [
                ("app.name", Some("env('APP_NAME')")),
                ("app.env", Some("'local'"))
            ]
        );
        let views = plugin.completion(&doc("app/X.php", text), at(text, "view('", 6), None);
        assert_eq!(
            labels(&views),
            ["components.alert", "layouts.app", "users.index", "welcome"]
        );
        let disks = plugin.completion(&doc("app/X.php", text), at(text, "disk('", 6), None);
        assert_eq!(labels(&disks), ["local", "s3"]);
        let guards = plugin.completion(&doc("app/X.php", text), at(text, "auth('", 6), None);
        assert_eq!(labels(&guards), ["web", "api"]);
    }

    #[test]
    fn completes_eloquent_columns_relations_and_rules() {
        let _host = setup();
        let mut plugin = Laravel::default();
        let text = "<?php\nUser::query()->where('')->with('posts.')->get();\n$request->validate(['email' => 'required|exists:users,']);\n";
        let d = doc("app/X.php", text);
        let cols = plugin.completion(&d, at(text, "where('", 7), None);
        assert_eq!(labels(&cols), ["id", "name", "email"]);
        let rels = plugin.completion(&d, at(text, "posts.'", 6), None);
        assert_eq!(labels(&rels), ["author"]);
        let rule_cols = plugin.completion(&d, at(text, "users,'", 6), None);
        assert_eq!(labels(&rule_cols), ["id", "name", "email"]);
        let rules = plugin.completion(&d, at(text, "required|", 9), None);
        assert!(labels(&rules).contains(&"exists"));
        let model = doc("app/Models/User.php", USER);
        let fillable = plugin.completion(&model, at(USER, "''", 1), None);
        assert_eq!(labels(&fillable), ["id", "name", "email"]);
    }

    #[test]
    fn every_prefix_of_a_project_file_is_handled_without_panicking() {
        const SCHEMA: &str = "<?php
return new class extends Migration {
    public function up(): void
    {
        Schema::create('comments', function (Blueprint $table) {
            $table->id();
            $table->foreignId('post_id')->constrained()->cascadeOnDelete();
            $table->foreignId('author_id')->constrained('users');
            $table->foreign('category_id')->references('id')->on('categories');
            $table->string('slug')->unique('comments_slug_unique');
            $table->index(['status', 'email']);
            $table->dropColumn(['legacy', 'note']);
            $table->renameColumn('code', 'reference');
            $table->dropMorphs('owner');
        });
        Schema::rename('orders', 'purchases');
    }

    public function down(): void
    {
        Schema::dropIfExists('comments');
    }
};
";
        let files = [
            (
                "database/migrations/2024_01_01_000000_create_tables.php",
                MIGRATION,
            ),
            (
                "database/migrations/2024_03_01_000000_create_comments.php",
                SCHEMA,
            ),
            ("app/Models/User.php", USER),
            ("app/Models/Post.php", POST),
            ("app/Http/Controllers/UsersController.php", CONTROLLER),
            ("routes/web.php", ROUTES),
        ];
        let mut failures = Vec::new();
        for (path, full) in files {
            for end in (0..=full.len()).filter(|&e| full.is_char_boundary(e)) {
                let prefix = &full[..end];
                let run = std::panic::catch_unwind(|| {
                    let host = setup();
                    host.add_file(path, prefix);
                    let mut plugin = Laravel::default();
                    let other = "<?php
Post::where('');
User::where('');
";
                    plugin.completion(&doc("app/X.php", other), at(other, "where('", 7), None);
                    let d = doc(path, prefix);
                    let pos = position(prefix, prefix.len());
                    plugin.inspect(&d.path, prefix);
                    plugin.line_markers(&d);
                    plugin.completion(&d, pos, None);
                    plugin.definition(&d, pos);
                    plugin.related_edges(&d.path, prefix);
                    plugin.usage_edges(&d.path, prefix);
                });
                if run.is_err() {
                    failures.push(format!("{path} cut at byte {end}"));
                }
            }
        }
        assert!(
            failures.is_empty(),
            "panicked on:
{}",
            failures.join(
                "
"
            )
        );
    }

    #[test]
    fn columns_complete_while_a_migration_ends_in_an_unfinished_call() {
        for modifier in ["index(", "unique(", "constrained("] {
            let host = setup();
            host.add_file(
                "database/migrations/2024_02_01_000000_add_subtitle_to_posts.php",
                &format!(
                    "<?php
Schema::table('posts', function (Blueprint $table) {{
    $table->string('subtitle')->{modifier}"
                ),
            );
            let mut plugin = Laravel::default();
            let text = "<?php
Post::where('');
";
            let cols = plugin.completion(&doc("app/X.php", text), at(text, "where('", 7), None);
            assert_eq!(labels(&cols), ["id", "title", "subtitle"], "{modifier}");
        }
    }

    #[test]
    fn untyped_closure_parameters_get_their_model() {
        let _host = setup();
        let mut plugin = Laravel::default();
        let cases = [
            (
                "<?php\nGate::define('x', fn (User $user) => User::query()->notBlockedBy($user)\n    ->whereDoesntHave('posts', fn($query) => $query->where('|', true))\n    ->exists());\n",
                vec!["id", "title"],
            ),
            (
                "<?php\nUser::query()->where(fn($q) => $q->where('|'))->get();\n",
                vec!["id", "name", "email"],
            ),
            (
                "<?php\nUser::with(['posts' => fn ($q) => $q->orderBy('|')])->get();\n",
                vec!["id", "title"],
            ),
            (
                "<?php\nUser::whereHas('posts', function ($q) {\n    $q->whereHas('author', fn($a) => $a->where('|'));\n})->get();\n",
                vec!["id", "name", "email"],
            ),
            (
                "<?php\nfunction show(User $user) {\n    return $user->posts()->where('|')->get();\n}\n",
                vec!["id", "title"],
            ),
            (
                "<?php\nUser::whereHas('posts', fn($q) => $q->where('title', 1))->where('|')->get();\n",
                vec!["id", "name", "email"],
            ),
            ("<?php\n$foo->where('|');\n", vec![]),
        ];
        for (raw, want) in cases {
            let cursor = raw.find('|').unwrap();
            let text = raw.replacen('|', "", 1);
            let got = plugin.completion(&doc("app/X.php", &text), position(&text, cursor), None);
            assert_eq!(labels(&got), want, "{raw}");
        }
        let text = "<?php\nUser::query()->get()->each(fn($u) => $u->);\n";
        let got = plugin.completion(&doc("app/X.php", text), at(text, "$u->", 4), None);
        assert!(labels(&got).contains(&"posts"), "{:?}", labels(&got));
        let text = "<?php\nUser::whereHas('posts', fn($q) => $q->where('title', 1))->get();\n";
        let targets = plugin.definition(&doc("app/X.php", text), at(text, "'title", 2));
        assert!(
            targets
                .iter()
                .any(|l| l.path.ends_with("create_tables.php")),
            "{targets:?}"
        );
    }

    #[test]
    fn a_gate_definition_leads_to_its_usages() {
        let host = setup();
        let provider = "<?php\nclass AuthServiceProvider {\n    public function boot() {\n        Gate::define('see-profile', fn (User $user) => true);\n    }\n}\n";
        host.add_file("app/Providers/AuthServiceProvider.php", provider);
        host.add_file(
            "app/Http/Controllers/ProfileController.php",
            "<?php\nclass ProfileController {\n    public function show() {\n        $this->authorize('see-profile');\n        return Gate::allows('see-profile') ? 1 : Gate::denies('other');\n    }\n}\n",
        );
        host.add_file(
            "resources/views/profile.blade.php",
            "@can('see-profile')\nx\n@endcan\n",
        );
        host.add_file(
            "routes/api.php",
            "<?php\nRoute::get('/p', fn () => 1)->middleware('can:see-profile');\n",
        );
        let mut plugin = Laravel::default();
        let d = doc("app/Providers/AuthServiceProvider.php", provider);
        let mut found: Vec<(String, u32)> = plugin
            .definition(&d, at(provider, "see-profile", 3))
            .into_iter()
            .map(|l| {
                (
                    l.path.trim_start_matches("/project/").to_owned(),
                    l.range.start.line,
                )
            })
            .collect();
        found.sort();
        assert_eq!(
            found,
            [
                ("app/Http/Controllers/ProfileController.php".to_owned(), 3),
                ("app/Http/Controllers/ProfileController.php".to_owned(), 4),
                ("resources/views/profile.blade.php".to_owned(), 0),
                ("routes/api.php".to_owned(), 1),
            ]
        );
    }

    #[test]
    fn a_config_key_definition_lists_its_usages() {
        let host = setup();
        let app_config = "<?php\nreturn [\n    'name' => env('APP_NAME', 'Laravel'),\n    'mail' => [\n        'from' => 'noreply@example.test',\n    ],\n    'alias' => config('services.mail.driver'),\n];\n";
        let services_mail = "<?php\nreturn [\n    'driver' => 'smtp',\n];\n";
        host.add_file("config/app.php", app_config);
        host.add_file("config/services/mail.php", services_mail);
        host.add_file(
            "app/Services/Mailer.php",
            "<?php\nclass Mailer {\n    public function send() {\n        Config::get('app.name');\n        config('app.mail');\n        config('app.mail.from');\n        config('services.mail.driver');\n    }\n}\n",
        );
        host.add_file(
            "resources/views/header.blade.php",
            "<title>{{ config('app.name') }}</title>\n",
        );

        let mut plugin = Laravel::default();
        let app_doc = doc("config/app.php", app_config);
        let paths_and_lines = |locs: Vec<Location>| -> Vec<(String, u32)> {
            let mut pairs: Vec<_> = locs
                .into_iter()
                .map(|l| {
                    (
                        l.path.trim_start_matches("/project/").to_owned(),
                        l.range.start.line,
                    )
                })
                .collect();
            pairs.sort();
            pairs
        };

        assert_eq!(
            paths_and_lines(plugin.definition(&app_doc, at(app_config, "'name'", 0))),
            [
                ("app/Http/Controllers/UsersController.php".to_owned(), 5),
                ("app/Services/Mailer.php".to_owned(), 3),
                ("resources/views/header.blade.php".to_owned(), 0),
            ]
        );
        assert_eq!(
            paths_and_lines(plugin.definition(&app_doc, at(app_config, "mail", 1))),
            [
                ("app/Services/Mailer.php".to_owned(), 4),
                ("app/Services/Mailer.php".to_owned(), 5),
            ]
        );

        let mail_doc = doc("config/services/mail.php", services_mail);
        assert_eq!(
            paths_and_lines(plugin.definition(&mail_doc, at(services_mail, "driver", 2))),
            [
                ("app/Services/Mailer.php".to_owned(), 6),
                ("config/app.php".to_owned(), 6),
            ]
        );

        let forward = plugin.definition(&app_doc, at(app_config, "services.mail.driver", 3));
        assert_eq!(
            paths_and_lines(forward),
            [("config/services/mail.php".to_owned(), 2)]
        );
    }

    #[test]
    fn config_keys_in_psr4_packages_list_sibling_usages_without_prefix_collisions() {
        let host = setup();
        host.add_file(
            "composer.json",
            r#"{"require":{"laravel/framework":"^11.0"},"autoload":{"psr-4":{"App\\":"app/","Acme\\Carriers\\":"packages/carriers/"}}}"#,
        );
        let carriers = "<?php\nreturn [\n    'express' => [\n        'vn' => ['url' => 'https://vn.example.test'],\n        'my' => ['url' => 'https://my.example.test'],\n        'my_v2' => ['url' => 'https://my2.example.test'],\n    ],\n];\n";
        host.add_file("config/carriers.php", carriers);
        host.add_file(
            "packages/carriers/Client.php",
            "<?php\nnamespace Acme\\Carriers;\nclass Client {\n    public function vn() { return config('carriers.express.vn'); }\n    public function my() { return config('carriers.express.my'); }\n    public function myV2() { return config('carriers.express.my_v2'); }\n}\n",
        );
        let mut plugin = Laravel::default();
        let doc = doc("config/carriers.php", carriers);
        let paths_and_lines = |locs: Vec<Location>| -> Vec<(String, u32)> {
            locs.into_iter()
                .map(|l| {
                    (
                        l.path.trim_start_matches("/project/").to_owned(),
                        l.range.start.line,
                    )
                })
                .collect()
        };
        assert_eq!(
            paths_and_lines(plugin.definition(&doc, at(carriers, "'vn'", 0))),
            [("packages/carriers/Client.php".to_owned(), 3)]
        );
        assert_eq!(
            paths_and_lines(plugin.definition(&doc, at(carriers, "'my'", 0))),
            [("packages/carriers/Client.php".to_owned(), 4)]
        );
        assert_eq!(
            paths_and_lines(plugin.definition(&doc, at(carriers, "my_v2", 0))),
            [("packages/carriers/Client.php".to_owned(), 5)]
        );
    }

    #[test]
    fn published_package_config_lists_vendor_usages() {
        let host = setup();
        let config = "<?php\nreturn [\n    'webhook' => null,\n    'threshold' => 5,\n];\n";
        host.add_file("config/n-plus-one-monitor.php", config);
        host.add_file(
            "vendor/acme/monitor/src/Config/n-plus-one-monitor.php",
            "<?php\nreturn ['webhook' => null];\n",
        );
        host.add_file(
            "vendor/acme/monitor/src/MonitorServiceProvider.php",
            "<?php\nnamespace Acme\\Monitor;\nclass MonitorServiceProvider {\n    public function boot() {\n        config('n-plus-one-monitor.webhook');\n        config('n-plus-one-monitor.threshold', 3);\n    }\n}\n",
        );
        let mut plugin = Laravel::default();
        let doc = doc("config/n-plus-one-monitor.php", config);
        let paths_and_lines = |locs: Vec<Location>| -> Vec<(String, u32)> {
            let mut pairs: Vec<_> = locs
                .into_iter()
                .map(|l| {
                    (
                        l.path.trim_start_matches("/project/").to_owned(),
                        l.range.start.line,
                    )
                })
                .collect();
            pairs.sort();
            pairs
        };
        assert_eq!(
            paths_and_lines(plugin.definition(&doc, at(config, "'webhook'", 0))),
            [(
                "vendor/acme/monitor/src/MonitorServiceProvider.php".to_owned(),
                4
            )]
        );
        assert_eq!(
            paths_and_lines(plugin.definition(&doc, at(config, "'threshold'", 0))),
            [(
                "vendor/acme/monitor/src/MonitorServiceProvider.php".to_owned(),
                5
            )]
        );
    }

    #[test]
    fn models_extending_a_model_inherit_its_relations_and_scopes() {
        let host = setup();
        host.add_file(
            "app/Models/Product.php",
            "<?php\nnamespace App\\Models;\n\nclass Product extends Model\n{\n    public function category()\n    {\n        return $this->belongsTo(Category::class);\n    }\n\n    public function scopePublished($query) {}\n}\n",
        );
        host.add_file(
            "app/Models/DigitalProduct.php",
            "<?php\nnamespace App\\Models;\n\nclass DigitalProduct extends Product\n{\n    public function downloads()\n    {\n        return $this->hasMany(Download::class);\n    }\n}\n",
        );
        host.add_file(
            "app/Models/Ebook.php",
            "<?php\nnamespace App\\Models;\n\nclass Ebook extends DigitalProduct\n{\n}\n",
        );
        let mut plugin = Laravel::default();
        let text = "<?php\nclass ShopController\n{\n    public function show()\n    {\n        $book = Ebook::find(1);\n        $book->\n        Ebook::published();\n    }\n}\n";
        let d = doc("app/Http/Controllers/ShopController.php", text);
        let found = plugin.completion(&d, at(text, "$book->\n", 7), None);
        let found = labels(&found);
        assert!(
            found.contains(&"category") && found.contains(&"downloads"),
            "{found:?}"
        );
        let scope = plugin.definition(&d, at(text, "published()", 2));
        assert!(
            scope
                .iter()
                .any(|l| l.path.ends_with("app/Models/Product.php")),
            "{scope:?}"
        );
    }

    #[test]
    fn a_scope_definition_leads_to_its_usages() {
        let host = setup();
        let model = "<?php\nnamespace App\\Models;\n\nclass Product extends Model\n{\n    public function scopePublished(Builder $query): void\n    {\n        $query->whereNotNull('published_at');\n    }\n\n    #[Scope]\n    protected function cheap(Builder $query): void\n    {\n        $query->where('price', '<', 10);\n    }\n\n    public function latestPublished()\n    {\n        return static::published()->latest();\n    }\n}\n";
        host.add_file("app/Models/Product.php", model);
        host.add_file(
            "app/Http/Controllers/ProductController.php",
            "<?php\nclass ProductController {\n    public function index() {\n        $a = Product::published()->get();\n        $b = Product::query()->cheap()->published()->get();\n        $c = Order::published();\n        $d = $published;\n    }\n}\n",
        );
        let mut plugin = Laravel::default();
        let d = doc("app/Models/Product.php", model);
        let lines_of = |found: Vec<Location>| {
            let mut out: Vec<(String, u32)> = found
                .into_iter()
                .map(|l| {
                    (
                        l.path.trim_start_matches("/project/").to_owned(),
                        l.range.start.line,
                    )
                })
                .collect();
            out.sort();
            out
        };
        assert_eq!(
            lines_of(plugin.definition(&d, at(model, "scopePublished", 6))),
            [
                ("app/Http/Controllers/ProductController.php".to_owned(), 3),
                ("app/Http/Controllers/ProductController.php".to_owned(), 4),
                ("app/Models/Product.php".to_owned(), 18),
            ]
        );
        assert_eq!(
            lines_of(plugin.definition(&d, at(model, "cheap(Builder", 2))),
            [("app/Http/Controllers/ProductController.php".to_owned(), 4)]
        );
        let controller = "<?php\nclass ProductController {\n    public function index(Product $product) {\n        $a = Product::published()->get();\n        $b = $product->cheap();\n        $c = Product::query()->published();\n    }\n}\n";
        host.add_file("app/Http/Controllers/ProductController.php", controller);
        let c = doc("app/Http/Controllers/ProductController.php", controller);
        assert_eq!(
            lines_of(plugin.definition(&c, at(controller, "published()->get", 3))),
            [("app/Models/Product.php".to_owned(), 5)]
        );
        assert_eq!(
            lines_of(plugin.definition(&c, at(controller, "cheap()", 2))),
            [("app/Models/Product.php".to_owned(), 11)]
        );
        assert_eq!(
            lines_of(plugin.definition(&c, at(controller, "published();", 2))),
            [("app/Models/Product.php".to_owned(), 5)]
        );
    }

    #[test]
    fn completes_middleware_guards_and_controller_methods() {
        let _host = setup();
        let mut plugin = Laravel::default();
        let text = "<?php\nRoute::middleware('auth:')->get('/x', [UsersController::class, '']);\n";
        let d = doc("routes/api.php", text);
        let guards = plugin.completion(&d, at(text, "auth:'", 5), None);
        assert_eq!(labels(&guards), ["web", "api"]);
        let methods = plugin.completion(&d, at(text, ", '']", 3), None);
        assert_eq!(labels(&methods), ["__invoke", "store"]);
        let mw = plugin.completion(&d, at(text, "auth:", 2), None);
        assert!(labels(&mw).contains(&"auth"));
    }

    #[test]
    fn completes_and_navigates_blade_components() {
        let _host = setup();
        let mut plugin = Laravel::default();
        let text = "<div>\n    <x-al\n</div>\n";
        let d = doc("resources/views/home.blade.php", text);
        let items = plugin.completion(&d, at(text, "<x-al", 5), None);
        assert_eq!(labels(&items), ["alert"]);
        let defs = plugin.definition(&d, at(text, "<x-al", 4));
        assert!(defs.is_empty());
        let text = "<x-alert type=\"error\" />\n";
        let d = doc("resources/views/home.blade.php", text);
        let defs = plugin.definition(&d, at(text, "alert", 2));
        assert_eq!(
            defs[0].path,
            "/project/resources/views/components/alert.blade.php"
        );
    }

    #[test]
    fn goes_to_definitions() {
        let _host = setup();
        let mut plugin = Laravel::default();
        let controller = doc("app/Http/Controllers/UsersController.php", CONTROLLER);
        let view = plugin.definition(&controller, at(CONTROLLER, "users.index", 2));
        assert_eq!(
            view[0].path,
            "/project/resources/views/users/index.blade.php"
        );
        let config = plugin.definition(&controller, at(CONTROLLER, "app.name", 1));
        assert_eq!(
            (config[0].path.as_str(), config[0].range.start),
            ("/project/config/app.php", Position::new(2, 5))
        );
        let blade_text =
            "@extends('layouts.app')\n<a href=\"{{ route('admin.users.index') }}\">x</a>\n";
        let blade = doc("resources/views/users/index.blade.php", blade_text);
        let route = plugin.definition(&blade, at(blade_text, "admin.users", 3));
        assert_eq!(
            (route[0].path.as_str(), route[0].range.start.line),
            ("/project/routes/web.php", 3)
        );
        let routes = doc("routes/web.php", ROUTES);
        let method = plugin.definition(&routes, at(ROUTES, "'store'", 2));
        assert_eq!(
            method[0].path,
            "/project/app/Http/Controllers/UsersController.php"
        );
        let by_name = plugin.definition(&routes, at(ROUTES, "users.index", 3));
        assert_eq!(
            (by_name[0].path.as_str(), by_name[0].range.start.line),
            ("/project/app/Http/Controllers/UsersController.php", 3)
        );
        let by_uri = plugin.definition(&routes, at(ROUTES, "/users', [", 2));
        assert_eq!(
            (by_uri[0].path.as_str(), by_uri[0].range.start.line),
            ("/project/app/Http/Controllers/UsersController.php", 8)
        );
        let relation_text = "<?php\nPost::with('author')->get();\n";
        let rel_def = plugin.definition(
            &doc("app/X.php", relation_text),
            at(relation_text, "author", 1),
        );
        assert_eq!(rel_def[0].path, "/project/app/Models/Post.php");
    }

    #[test]
    fn route_string_actions_navigate_with_namespaces_and_inheritance() {
        let host = setup();
        host.add_file(
            "app/Http/Controllers/BaseController.php",
            "<?php\nnamespace App\\Http\\Controllers;\n\nclass BaseController\n{\n    public function shared() {}\n}\n",
        );
        host.add_file(
            "app/Http/Controllers/Admin/OrderController.php",
            "<?php\nnamespace App\\Http\\Controllers\\Admin;\n\nuse App\\Http\\Controllers\\BaseController;\n\nclass OrderController extends BaseController\n{\n    public function index() {}\n}\n",
        );
        host.add_file(
            "app/Http/Controllers/Api/OrderController.php",
            "<?php\nnamespace App\\Http\\Controllers\\Api;\n\nclass OrderController\n{\n    public function index() {}\n}\n",
        );
        host.add_file(
            "app/Http/Controllers/Billing/InvoiceController.php",
            "<?php\nnamespace App\\Http\\Controllers\\Billing;\n\nclass InvoiceController\n{\n    public function index() {}\n}\n",
        );
        let route_text = r#"<?php
use App\Http\Controllers\Api\OrderController as ApiOrderController;

Route::namespace('Admin')->group(function () {
    Route::get('/admin-orders', 'OrderController@index');
    Route::get('/admin-shared', 'OrderController@shared');
});
Route::get('/api-orders', 'Api\OrderController@index');
Route::group(['namespace' => 'Billing'], function () {
    Route::resource('invoices', 'InvoiceController');
});
Route::controller(ApiOrderController::class)->group(function () {
    Route::get('/ctrl-orders', 'index');
});
"#;
        let routes_doc = doc("routes/api.php", route_text);
        let mut plugin = Laravel::default();

        let admin_class =
            plugin.definition(&routes_doc, at(route_text, "OrderController@index", 3));
        assert_eq!(admin_class.len(), 1);
        assert_eq!(
            (
                admin_class[0].path.as_str(),
                admin_class[0].range.start.line
            ),
            ("/project/app/Http/Controllers/Admin/OrderController.php", 5)
        );

        let admin_method =
            plugin.definition(&routes_doc, at(route_text, "OrderController@index'", 17));
        assert_eq!(admin_method.len(), 1);
        assert_eq!(
            (
                admin_method[0].path.as_str(),
                admin_method[0].range.start.line
            ),
            ("/project/app/Http/Controllers/Admin/OrderController.php", 7)
        );

        let inherited =
            plugin.definition(&routes_doc, at(route_text, "OrderController@shared", 17));
        assert_eq!(inherited.len(), 1);
        assert_eq!(
            (inherited[0].path.as_str(), inherited[0].range.start.line),
            ("/project/app/Http/Controllers/BaseController.php", 5)
        );

        let api_method = plugin.definition(
            &routes_doc,
            at(route_text, "Api\\OrderController@index", 20),
        );
        assert_eq!(api_method.len(), 1);
        assert_eq!(
            (api_method[0].path.as_str(), api_method[0].range.start.line),
            ("/project/app/Http/Controllers/Api/OrderController.php", 5)
        );

        let resource_ctrl =
            plugin.definition(&routes_doc, at(route_text, "'InvoiceController'", 3));
        assert_eq!(resource_ctrl.len(), 1);
        assert_eq!(
            (
                resource_ctrl[0].path.as_str(),
                resource_ctrl[0].range.start.line
            ),
            (
                "/project/app/Http/Controllers/Billing/InvoiceController.php",
                3
            )
        );

        let grouped_ctrl =
            plugin.definition(&routes_doc, at(route_text, "'/ctrl-orders', 'index'", 18));
        assert_eq!(grouped_ctrl.len(), 1);
        assert_eq!(
            (
                grouped_ctrl[0].path.as_str(),
                grouped_ctrl[0].range.start.line
            ),
            ("/project/app/Http/Controllers/Api/OrderController.php", 5)
        );
    }

    #[test]
    fn marks_views_in_the_gutter() {
        let _host = setup();
        let markers = Laravel::default()
            .line_markers(&doc("app/Http/Controllers/UsersController.php", CONTROLLER));
        let summary: Vec<_> = markers
            .iter()
            .map(|m| (m.line, m.tooltip.as_str()))
            .collect();
        assert_eq!(
            summary,
            [(5, "Go to view resources/views/users/index.blade.php")]
        );
    }

    #[test]
    fn offers_to_add_missing_translations() {
        let _host = setup();
        let text = "<?php\n__('Good morning');\n";
        let actions = Laravel::default().code_actions(
            &doc("app/X.php", text),
            Range::new(at(text, "Good", 1), at(text, "Good", 1)),
        );
        assert_eq!(actions.len(), 1);
        assert_eq!(actions[0].title, "Add 'Good morning' to lang/en.json");
        assert_eq!(
            actions[0].edits[0].1[0].text,
            ",\n    \"Good morning\": \"Good morning\""
        );
    }

    #[test]
    fn reports_and_fills_translations_missing_in_a_locale() {
        let host = setup();
        host.add_file(
            "lang/en/shop.php",
            "<?php

return [
    'title' => 'Shop',
    'cart' => 'Your cart',
];
",
        );
        host.add_file(
            "lang/pt_BR/shop.php",
            "<?php

return [
    'title' => 'Loja',
];
",
        );
        host.add_file(
            "lang/pt_BR.json",
            "{
    \"Hello\": \"Olá\"
}
",
        );
        let mut plugin = Laravel::default();
        let text = "<?php
__('shop.cart');
__('shop.title');
__('Hello');
";
        let problems = plugin.inspect("/project/app/X.php", text);
        let messages: Vec<&str> = problems.iter().map(|p| p.message.as_str()).collect();
        assert_eq!(messages, ["Translation 'shop.cart' is missing in pt_BR"]);
        let actions = plugin.code_actions(
            &doc("app/X.php", text),
            Range::new(at(text, "cart", 1), at(text, "cart", 1)),
        );
        assert_eq!(actions.len(), 1);
        assert_eq!(actions[0].title, "Add 'shop.cart' to lang/pt_BR/shop.php");
        assert_eq!(
            actions[0].edits[0].1[0].text,
            "
    'cart' => 'Your cart',"
        );
        let none = plugin.code_actions(
            &doc("app/X.php", text),
            Range::new(at(text, "title", 1), at(text, "title", 1)),
        );
        assert!(none.is_empty());
    }

    #[test]
    fn adds_missing_translations_to_resources_lang_on_older_laravel() {
        let host = setup();
        host.add_file(
            "resources/lang/en/messages.php",
            "<?php\n\nreturn [\n    'welcome' => 'Welcome',\n];\n",
        );
        let text = "<?php\n__('messages.brand_new');\n";
        let actions = Laravel::default().code_actions(
            &doc("app/X.php", text),
            Range::new(at(text, "brand", 1), at(text, "brand", 1)),
        );
        let titles: Vec<&str> = actions.iter().map(|a| a.title.as_str()).collect();
        assert!(
            titles.contains(&"Add 'messages.brand_new' to resources/lang/en/messages.php"),
            "{titles:?}"
        );
    }

    #[test]
    fn reports_unescaped_request_data_in_blade_when_files_open() {
        let host = setup();
        host.add_file(
            "resources/views/search.blade.php",
            "<p>{!! request('q') !!}</p>
<p>{!! $post->body !!}</p>
",
        );
        let mut plugin = Laravel::default();
        plugin
            .activate(&host.context("pedro.laravel-openidea"))
            .unwrap();
        let path = "/project/resources/views/search.blade.php";
        plugin.handle_events(&[Event::FileOpened(path.into())], &host.invocation());
        let diagnostics = host.diagnostics();
        let codes: Vec<String> = diagnostics[path]
            .iter()
            .filter_map(|d| d.code.clone())
            .collect();
        assert_eq!(codes, ["laravel.unescaped-request"]);
    }

    #[test]
    fn reports_unknown_views_when_files_open() {
        let host = setup();
        let mut plugin = Laravel::default();
        plugin
            .activate(&host.context("pedro.laravel-openidea"))
            .unwrap();
        let path = "/project/resources/views/welcome.blade.php";
        plugin.handle_events(&[Event::FileOpened(path.into())], &host.invocation());
        let diagnostics = host.diagnostics();
        let items = &diagnostics[path];
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].message, "View 'partials.missing' not found");
        assert_eq!(items[0].range.start, Position::new(1, 10));
        assert_eq!(host.status_items()[STATUS_ID].text, "Laravel 12.3.0");
    }

    #[test]
    fn supports_openapi_attributes() {
        let host = setup();
        host.add_file(
            "app/Docs/UserSchema.php",
            "<?php\nuse OpenApi\\Attributes as OA;\n#[OA\\Schema(schema: 'UserSchema', required: ['id'], properties: [new OA\\Property(property: 'id', type: 'integer')])]\nclass UserSchema {}\n#[OA\\SecurityScheme(securityScheme: 'bearerAuth', type: 'http')]\nclass Security {}\n",
        );
        let mut plugin = Laravel::default();
        let text = "<?php\nuse OpenApi\\Attributes as OA;\n#[OA\\Get(path: '/users/{user}', security: [['' => []]], parameters: [new OA\\Parameter(name: '', in: 'path')], responses: [new OA\\Response(response: 200, content: new OA\\JsonContent(ref: '#/components/schemas/User'))])]\n#[OA\\Schema(schema: 'Local', required: [''], properties: [new OA\\Property(property: 'email')])]\nclass C {}\n";
        let d = doc("app/Http/Controllers/C.php", text);
        let refs = plugin.completion(&d, at(text, "/User'", 5), None);
        assert_eq!(labels(&refs), ["#/components/schemas/UserSchema"]);
        let security = plugin.completion(&d, at(text, "[['", 3), None);
        assert_eq!(labels(&security), ["bearerAuth"]);
        let params = plugin.completion(&d, at(text, "name: '", 7), None);
        assert_eq!(labels(&params), ["user"]);
        let required = plugin.completion(&d, at(text, "required: ['", 12), None);
        assert_eq!(labels(&required), ["email"]);
        let paths = plugin.completion(&d, at(text, "path: '", 7), None);
        assert!(labels(&paths).contains(&"/users"));
        let ok = "<?php\nuse OpenApi\\Attributes as OA;\nnew OA\\JsonContent(ref: '#/components/schemas/UserSchema');\nnew OA\\JsonContent(ref: '#/components/schemas/Missing');\n";
        let defs = plugin.definition(&doc("app/X.php", ok), at(ok, "UserSchema'", 2));
        assert_eq!(defs[0].path, "/project/app/Docs/UserSchema.php");
        let problems = plugin.inspect("/project/app/X.php", ok);
        assert_eq!(problems.len(), 1);
        assert_eq!(
            problems[0].message,
            "OpenAPI component '#/components/schemas/Missing' not found"
        );
    }

    #[test]
    fn completes_model_attributes_and_members() {
        let _host = setup();
        let mut plugin = Laravel::default();
        let attr = "<?php\n#[Fillable([''])]\n#[Table('users')]\nclass User extends Authenticatable\n{\n    protected $fil\n}\n";
        let d = doc("app/Models/User.php", attr);
        let cols = plugin.completion(&d, at(attr, "(['", 3), None);
        assert_eq!(labels(&cols), ["id", "name", "email"]);
        assert_eq!(
            cols[0].kind,
            Some(openidea_plugin::providers::CompletionKind::Field)
        );
        let members = plugin.completion(&d, at(attr, "$fil\n", 4), None);
        assert_eq!(labels(&members), ["$fillable"]);
        assert_eq!(
            members[0].insert_text,
            "protected $fillable = [\n        'name',\n        'email',\n    ];"
        );
        assert_eq!(
            members[0].replace.unwrap().start,
            at(attr, "protected $fil", 0)
        );
        let post = "<?php\nclass Post extends Model\n{\n    use HasFactory;\n    aut\n}\n";
        let rel = plugin.completion(
            &doc("app/Models/Post.php", post),
            at(post, "aut\n", 3),
            None,
        );
        assert!(members_only(&rel).is_empty(), "author() already exists");
        let user = "<?php\nclass User extends Authenticatable\n{\n    pos\n}\n";
        let has_many = plugin.completion(
            &doc("app/Models/User.php", user),
            at(user, "pos\n", 3),
            None,
        );
        assert!(
            labels(&has_many).is_empty(),
            "posts() already exists in the indexed User model"
        );
    }

    #[test]
    fn relation_items_are_not_callable() {
        let _host = setup();
        let text = "<?php\nUser::with('')->get();\n";
        let items = Laravel::default().completion(&doc("app/X.php", text), at(text, "('", 2), None);
        assert_eq!(labels(&items), ["posts"]);
        assert_eq!(
            items[0].kind,
            Some(openidea_plugin::providers::CompletionKind::Reference)
        );
    }

    #[test]
    fn completes_blade_directives() {
        let host = setup();
        host.add_file(
            "app/Providers/BladeServiceProvider.php",
            "<?php
Blade::if('admin', fn () => true);
",
        );
        let text = "<div>
    @fore
    @adm
</div>
";
        let d = doc("resources/views/home.blade.php", text);
        let mut plugin = Laravel::default();
        let items = plugin.completion(&d, at(text, "@fore", 5), None);
        assert_eq!(
            labels(&items),
            [
                "@foreach",
                "@endforeach",
                "@forelse",
                "@endforelse",
                "@foreach … @end",
                "@forelse … @end"
            ]
        );
        assert_eq!(
            items[4].insert_text,
            "@foreach (${1:\\$items} as ${2:\\$item})\n\t$0\n@endforeach"
        );
        assert_eq!(items[0].replace.unwrap().start, at(text, "@fore", 0));
        let custom = plugin.completion(&d, at(text, "@adm", 4), None);
        assert_eq!(
            labels(&custom),
            ["@admin", "@elseadmin", "@unlessadmin", "@endadmin"]
        );
    }

    #[test]
    fn completes_the_psr4_namespace_of_the_file() {
        let host = setup();
        host.add_file(
            "composer.json",
            r#"{"require": {"laravel/framework": "^12.0"}, "autoload": {"psr-4": {"App\\": "app/"}}, "autoload-dev": {"psr-4": {"Tests\\": "tests/"}}}"#,
        );
        let mut plugin = Laravel::default();
        let text = "<?php\n\nnamespace \n";
        let items = plugin.completion(
            &doc("app/Http/Controllers/Admin/UserController.php", text),
            at(text, "namespace ", 10),
            None,
        );
        assert_eq!(labels(&items), ["App\\Http\\Controllers\\Admin"]);
        assert_eq!(items[0].insert_text, "App\\Http\\Controllers\\Admin;");
        let test = "<?php\nnamespace Tests\\F";
        let items = plugin.completion(
            &doc("tests/Feature/OrderTest.php", test),
            position(test, test.len()),
            None,
        );
        assert_eq!(labels(&items), ["Tests\\Feature"]);
    }

    #[test]
    fn checks_and_completes_enum_values_in_where_clauses() {
        let host = setup();
        host.add_file(
            "app/Models/Order.php",
            "<?php\nnamespace App\\Models;\n\nuse App\\Enums\\OrderStatus;\n\nclass Order extends Model\n{\n    protected function casts(): array\n    {\n        return ['status' => OrderStatus::class];\n    }\n}\n",
        );
        host.add_file(
            "app/Enums/OrderStatus.php",
            "<?php\nnamespace App\\Enums;\n\nenum OrderStatus: string\n{\n    case Pending = 'pending';\n    case Paid = 'paid';\n    case Refunded = 'refunded';\n}\n",
        );
        host.add_file(
            "database/migrations/2024_02_01_000000_create_orders.php",
            "<?php\nreturn new class extends Migration {\n    public function up(): void {\n        Schema::create('orders', function (Blueprint $table) {\n            $table->id();\n            $table->string('status');\n        });\n    }\n};\n",
        );
        let mut plugin = Laravel::default();
        let text = "<?php\nOrder::where('status', 'refused')->get();\nOrder::query()->where('status', '!=', 'paid')->orWhereIn('status', ['pending', 'lost'])->get();\nOrder::where('status', '');\n";
        let problems = plugin.inspect("/project/app/X.php", text);
        let messages: Vec<&str> = problems
            .iter()
            .filter(|p| p.code.as_deref() == Some("laravel.unknown-enum-value"))
            .map(|p| p.message.as_str())
            .collect();
        assert_eq!(
            messages,
            [
                "Column 'status' can never be 'refused': it is cast to OrderStatus ('pending', 'paid', 'refunded')",
                "Column 'status' can never be 'lost': it is cast to OrderStatus ('pending', 'paid', 'refunded')",
            ]
        );
        let d = doc("app/X.php", text);
        let actions = plugin.code_actions(
            &d,
            Range::new(at(text, "refused", 2), at(text, "refused", 2)),
        );
        assert!(actions.iter().any(|a| a.title == "Change to 'refunded'"));
        let values = plugin.completion(&d, at(text, "'status', '')", 11), None);
        assert_eq!(labels(&values), ["pending", "paid", "refunded"]);
        assert_eq!(values[0].detail.as_deref(), Some("OrderStatus::Pending"));
        let op = "<?php\nOrder::where('status', '<>', 'p');\n";
        let values = plugin.completion(&doc("app/Y.php", op), at(op, "'p')", 2), None);
        assert_eq!(labels(&values), ["pending", "paid"]);
        let columns = plugin.completion(&doc("app/Y.php", op), at(op, "'status'", 3), None);
        assert!(labels(&columns).contains(&"status"));
    }

    #[test]
    fn enum_warnings_follow_the_text_as_it_is_typed() {
        let host = setup();
        host.add_file(
            "app/Models/Order.php",
            "<?php\nnamespace App\\Models;\n\nuse App\\Enums\\OrderStatus;\n\nclass Order extends Model\n{\n    protected $casts = ['status' => OrderStatus::class];\n}\n",
        );
        host.add_file(
            "app/Enums/OrderStatus.php",
            "<?php\nnamespace App\\Enums;\n\nenum OrderStatus: string\n{\n    case Paid = 'paid';\n}\n",
        );
        host.add_file(
            "database/migrations/2024_02_01_000000_create_orders.php",
            "<?php\nreturn new class extends Migration {\n    public function up(): void {\n        Schema::create('orders', function (Blueprint $table) {\n            $table->id();\n            $table->string('status');\n        });\n    }\n};\n",
        );
        let mut plugin = Laravel::default();
        let path = "/project/app/X.php";
        host.add_file("app/X.php", "<?php\nOrder::where('status', 'paid');\n");
        plugin.handle_events(&[Event::FileOpened(path.into())], &host.invocation());
        let enum_problems = |host: &MockHost| {
            host.diagnostics()
                .get(path)
                .map(|d| {
                    d.iter()
                        .filter(|d| d.code.as_deref() == Some("laravel.unknown-enum-value"))
                        .count()
                })
                .unwrap_or(0)
        };
        assert_eq!(enum_problems(&host), 0);
        let mut typed = doc("app/X.php", "<?php\nOrder::where('status', 'pai');\n");
        typed.version = 2;
        plugin.line_markers(&typed);
        assert_eq!(enum_problems(&host), 1, "shows up while typing");
        typed.text = "<?php\nOrder::where('status', 'paid');\n".into();
        typed.version = 3;
        plugin.code_actions(&typed, Range::default());
        assert_eq!(enum_problems(&host), 0, "goes away while typing");
    }

    #[test]
    fn factories_complete_their_states_and_open_on_ctrl_click() {
        let host = setup();
        host.add_file(
            "database/factories/UserFactory.php",
            "<?php\nnamespace Database\\Factories;\n\nclass UserFactory extends Factory\n{\n    public function definition(): array { return []; }\n    public function unverified(): static { return $this; }\n}\n",
        );
        let mut plugin = Laravel::default();
        let text =
            "<?php\nUser::factory()->;\nUser::factory()->unverified()->create()->;\nUser::fac;\n";
        let d = doc("app/X.php", text);
        let states = plugin.completion(&d, at(text, "factory()->;", 11), None);
        let names = labels(&states);
        assert!(
            names.contains(&"unverified") && names.contains(&"count") && names.contains(&"create"),
            "{names:?}"
        );
        assert_eq!(names[0], "unverified");
        let made = plugin.completion(&d, at(text, "create()->;", 10), None);
        assert!(labels(&made).contains(&"email"), "{:?}", labels(&made));
        let statics = plugin.completion(&d, at(text, "User::fac;", 9), None);
        assert!(labels(&statics).contains(&"factory"));
        let found = plugin.definition(&d, at(text, "factory()->;", 2));
        assert_eq!(found[0].path, "/project/database/factories/UserFactory.php");
        assert_eq!(found[0].range.start.line, 3);
        let model = "<?php\nnamespace App\\Models;\n\nclass User extends Authenticatable\n{\n    use HasFactory;\n}\n";
        let found = plugin.definition(
            &doc("app/Models/User.php", model),
            at(model, "HasFactory;", 3),
        );
        assert_eq!(found[0].path, "/project/database/factories/UserFactory.php");
        assert_eq!(found[0].range.start.line, 3);
    }

    #[test]
    fn callbacks_complete_typed_closures_with_imports() {
        let _host = setup();
        let mut plugin = Laravel::default();
        let first = |plugin: &mut Laravel, text: &str| {
            let items =
                plugin.completion(&doc("app/X.php", text), position(text, text.len()), None);
            items
                .into_iter()
                .next()
                .map(|i| (i.label, i.insert_text, i.additional_edits))
        };
        let (label, insert, edits) = first(
            &mut plugin,
            "<?php\nnamespace App\\Http;\n\nUser::factory()->afterCreating(fn",
        )
        .unwrap();
        assert_eq!(label, "fn (User $user) =>");
        assert_eq!(insert, "fn (User \\$user) => $0");
        assert_eq!(edits[0].text, "\n\nuse App\\Models\\User;");
        let (label, _, edits) =
            first(&mut plugin, "<?php\nnamespace App\\Http;\n\nUser::where(fn").unwrap();
        assert_eq!(label, "fn (Builder $query) =>");
        assert!(
            edits[0]
                .text
                .contains("use Illuminate\\Database\\Eloquent\\Builder;")
        );
        let (label, _, _) =
            first(&mut plugin, "<?php\n$users = User::all();\n$users->map(f").unwrap();
        assert_eq!(label, "fn (User $user) =>");
        let (label, _, _) = first(&mut plugin, "<?php\nSchema::create('posts', fn").unwrap();
        assert_eq!(label, "fn (Blueprint $table) =>");
        let (label, insert, _) = first(&mut plugin, "<?php\nDB::transaction(function").unwrap();
        assert_eq!(label, "fn () =>");
        assert!(insert.starts_with("fn () =>"));
    }

    #[test]
    fn relation_snippets_use_the_models_the_migrations_point_to() {
        let host = setup();
        host.add_file(
            "app/Models/Order.php",
            "<?php\nnamespace App\\Models;\n\nclass Order extends Model\n{\n}\n",
        );
        host.add_file(
            "database/migrations/2024_02_01_000000_create_orders.php",
            "<?php\nreturn new class extends Migration {\n    public function up(): void {\n        Schema::create('orders', function (Blueprint $table) {\n            $table->id();\n            $table->foreignId('user_id');\n        });\n    }\n};\n",
        );
        let mut plugin = Laravel::default();
        let user =
            "<?php\nnamespace App\\Models;\n\nclass User extends Authenticatable\n{\n    hasm\n}\n";
        let items = plugin.completion(
            &doc("app/Models/User.php", user),
            at(user, "hasm\n", 4),
            None,
        );
        let item = items
            .iter()
            .find(|i| i.label == "hasmany orders → Order")
            .unwrap_or_else(|| panic!("{:?}", labels(&items)));
        assert!(
            item.insert_text
                .contains("public function orders(): HasMany")
        );
        assert!(item.insert_text.contains("hasMany(Order::class)"));
        assert!(!labels(&items).contains(&"hasmany"), "no placeholder model");
        let order =
            "<?php\nnamespace App\\Models;\n\nclass Order extends Model\n{\n    belongsto\n}\n";
        let items = plugin.completion(
            &doc("app/Models/Order.php", order),
            at(order, "belongsto\n", 9),
            None,
        );
        assert!(
            labels(&items).contains(&"belongsto user → User"),
            "{:?}",
            labels(&items)
        );
    }

    #[test]
    fn the_gutter_leads_to_the_usages_of_classes_and_scopes() {
        use openidea_plugin::views::{ViewEvent, Views};
        let host = setup();
        let controller = "<?php\nnamespace App\\Http\\Controllers;\n\nuse App\\Models\\User;\n\nclass ProfileController\n{\n    public function show(User $user) { return UserResource::make(User::active()->first()); }\n}\n";
        host.add_file("app/Http/Controllers/ProfileController.php", controller);
        let prune = "<?php\nnamespace App\\Jobs;\n\nuse App\\Models\\User;\n\nclass Prune\n{\n    // User::active()->delete();\n    public function handle() {}\n}\n";
        host.add_file("app/Jobs/Prune.php", prune);
        host.add_file(
            "app/Http/Resources/UserResource.php",
            "<?php\nnamespace App\\Http\\Resources;\n\nclass UserResource extends JsonResource\n{\n}\n",
        );
        host.add_file(
            "tests/Feature/UserTest.php",
            "<?php\nit('works', fn () => User::factory()->create());\n",
        );
        let model_text = "<?php\nnamespace App\\Models;\n\nclass User extends Authenticatable\n{\n    protected $fillable = ['name', ''];\n\n    public function scopeActive($query) { return $query; }\n\n    public function posts(): HasMany\n    {\n        return $this->hasMany(Post::class);\n    }\n}\n";
        host.add_file("app/Models/User.php", model_text);
        let mut plugin = Laravel::default();
        let model = doc("app/Models/User.php", model_text);
        plugin.handle_events(
            &[Event::FileOpened("/project/app/Models/User.php".into())],
            &host.invocation(),
        );
        assert!(
            !plugin
                .line_markers(&model)
                .iter()
                .any(|m| m.tooltip.contains("is used in")),
            "usages come from the document indexer now"
        );
        let edges = plugin.usage_edges("/project/app/Models/User.php", model_text);
        let markers: Vec<(&str, u32)> = edges
            .markers
            .iter()
            .map(|a| (a.key.as_str(), a.range.start.line))
            .collect();
        assert!(
            !markers.contains(&("laravel-usages#App\\Models\\User", 3)),
            "a model's gutter lists what belongs to it, not its usages: {markers:?}"
        );
        assert!(
            markers.contains(&("laravel-usages#scope:User.active", 7)),
            "{markers:?}"
        );
        let related = plugin.related_edges("/project/app/Models/User.php", model_text);
        let anchors = |list: &[openidea_plugin::indexing::Anchor]| -> Vec<(String, u32)> {
            list.iter()
                .map(|a| (a.key.clone(), a.range.start.line))
                .collect()
        };
        assert_eq!(
            anchors(&related.markers),
            related::ZONES.map(|zone| (format!("laravel-related#model:User|{zone}"), 3))
        );
        assert!(
            anchors(&related.definitions)
                .contains(&("laravel-related#model:User|src".to_owned(), 7)),
            "the scope is listed: {:?}",
            anchors(&related.definitions)
        );
        let edges = plugin.usage_edges(
            "/project/app/Http/Controllers/ProfileController.php",
            controller,
        );
        let definitions: Vec<(&str, u32)> = edges
            .definitions
            .iter()
            .map(|a| (a.key.as_str(), a.range.start.line))
            .collect();
        assert_eq!(
            definitions
                .iter()
                .filter(|(k, _)| *k == "laravel-usages#App\\Models\\User")
                .count(),
            2,
            "{definitions:?}"
        );
        assert!(
            definitions.iter().all(|(_, line)| *line == 7),
            "{definitions:?}"
        );
        assert!(definitions.contains(&("laravel-usages#scope:User.active", 7)));
        assert!(
            edges.markers.is_empty()
                || edges
                    .markers
                    .iter()
                    .all(|a| a.key.ends_with("ProfileController"))
        );
        let edges = plugin.usage_edges("/project/app/Jobs/Prune.php", prune);
        assert!(
            !edges
                .definitions
                .iter()
                .any(|a| a.key == "laravel-usages#App\\Models\\User"),
            "comments and imports are not usages"
        );
        let found = plugin.definition(&model, at(model_text, "User extends", 1));
        assert!(
            found.iter().all(|l| !l.path.ends_with("Prune.php")),
            "{found:?}"
        );
        assert!(
            found
                .iter()
                .any(|l| l.path.ends_with("ProfileController.php") && l.range.start.line == 7)
        );
        assert!(
            !found
                .iter()
                .any(|l| l.path.ends_with("ProfileController.php") && l.range.start.line == 3),
            "imports are not usages"
        );
        plugin
            .handle(
                "hub",
                ViewEvent::Message(r#"{"type":"model","name":"User","instance":"t"}"#.into()),
                &host.invocation(),
            )
            .unwrap();
        let (_, message) = host.view_messages().pop().unwrap();
        let message: serde_json::Value = serde_json::from_str(&message).unwrap();
        assert_eq!(message["type"], "modelresources");
        let titles: Vec<&str> = message["groups"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|g| g["title"].as_str())
            .collect();
        assert_eq!(
            titles,
            [
                "Model",
                "Migrations",
                "Relations",
                "Scopes",
                "Controllers",
                "Models",
                "Tests"
            ]
        );
    }

    #[test]
    fn enums_and_static_classes_complete_with_their_double_colon() {
        let host = setup();
        host.add_file(
            "app/Enums/OrderStatus.php",
            "<?php\nnamespace App\\Enums;\n\nenum OrderStatus: string\n{\n    case Paid = 'paid';\n}\n",
        );
        host.add_file(
            "app/Support/Money.php",
            "<?php\nnamespace App\\Support;\n\nclass Money\n{\n    public static function format(int $cents): string { return ''; }\n}\n",
        );
        host.add_file(
            "app/Services/Billing.php",
            "<?php\nnamespace App\\Services;\n\nclass Billing\n{\n    public function charge() {}\n}\n",
        );
        let mut plugin = Laravel::default();
        plugin.handle_events(
            &[Event::FileOpened(
                "/project/app/Enums/OrderStatus.php".into(),
            )],
            &host.invocation(),
        );
        let text = "<?php\nnamespace App\\Http\\Controllers;\n\nclass OrdersController\n{\n    public function index()\n    {\n        $status = Ord\n        $total = Mon\n        $b = Bil\n    }\n}\n";
        let d = doc("app/Http/Controllers/OrdersController.php", text);
        let items = plugin.completion(&d, at(text, "Ord\n", 3), None);
        let item = items.iter().find(|i| i.label == "OrderStatus::").unwrap();
        assert_eq!(item.insert_text, "OrderStatus::");
        assert_eq!(
            item.additional_edits[0].text,
            "\n\nuse App\\Enums\\OrderStatus;"
        );
        let items = plugin.completion(&d, at(text, "Mon\n", 3), None);
        assert!(labels(&items).contains(&"Money::"), "{:?}", labels(&items));
        let items = plugin.completion(&d, at(text, "Bil\n", 3), None);
        assert!(
            !labels(&items).contains(&"Billing::"),
            "{:?}",
            labels(&items)
        );
        let imported = "<?php\nnamespace App\\Http\\Controllers;\n\nuse App\\Enums\\OrderStatus;\n\nclass OrdersController\n{\n    public function index()\n    {\n        Ord\n    }\n}\n";
        let d = doc("app/Http/Controllers/OrdersController.php", imported);
        let items = plugin.completion(&d, at(imported, "Ord\n", 3), None);
        let item = items.iter().find(|i| i.label == "OrderStatus::");
        assert!(item.is_some(), "{:?}", labels(&items));
        assert!(item.unwrap().additional_edits.is_empty());
        host.add_file(
            "config/app.php",
            "<?php\nreturn [\n    'name' => 'x',\n    'aliases' => [\n        'Cache' => Illuminate\\Support\\Facades\\Cache::class,\n    ],\n];\n",
        );
        let facade = "<?php\nnamespace App\\Http\\Controllers;\n\nuse Illuminate\\Support\\Facades\\Cache;\n\nclass OrdersController\n{\n    public function index()\n    {\n        Cac\n    }\n}\n";
        let d = doc("app/Http/Controllers/OrdersController.php", facade);
        let items = plugin.completion(&d, at(facade, "Cac\n", 3), None);
        assert!(labels(&items).contains(&"Cache::"), "{:?}", labels(&items));
        let model = "<?php\nnamespace App\\Models;\n\nclass Order extends Model\n{\n    protected $casts = [\n        'status' => Ord\n    ];\n}\n";
        let items = plugin.completion(
            &doc("app/Models/Order.php", model),
            at(model, "Ord\n", 3),
            None,
        );
        assert_eq!(labels(&items), ["OrderStatus::class"]);
        assert_eq!(items[0].insert_text, "OrderStatus::class");
    }

    #[test]
    fn ctrl_click_on_a_cast_column_opens_its_enum_or_value_class() {
        let host = setup();
        host.add_file(
            "app/Enums/OrderStatus.php",
            "<?php\nnamespace App\\Enums;\n\nenum OrderStatus: string\n{\n    case Paid = 'paid';\n}\n",
        );
        host.add_file(
            "app/Support/Money.php",
            "<?php\nnamespace App\\Support;\n\nclass Money\n{\n    public function __construct(public int $cents) {}\n}\n",
        );
        host.add_file(
            "app/Casts/MoneyCast.php",
            "<?php\nnamespace App\\Casts;\n\nuse App\\Support\\Money;\n\nclass MoneyCast implements CastsAttributes\n{\n    public function get($model, $key, $value, $attributes): Money\n    {\n        return new Money((int) $value);\n    }\n}\n",
        );
        host.add_file(
            "app/Models/Order.php",
            "<?php\nnamespace App\\Models;\n\nuse App\\Casts\\MoneyCast;\nuse App\\Enums\\OrderStatus;\nuse Illuminate\\Database\\Eloquent\\Model;\n\nclass Order extends Model\n{\n    protected $casts = [\n        'status' => OrderStatus::class,\n        'total' => MoneyCast::class,\n    ];\n}\n",
        );
        host.add_file(
            "database/migrations/2024_01_02_000000_create_orders_table.php",
            "<?php\nSchema::create('orders', function (Blueprint $table) {\n    $table->id();\n    $table->string('status');\n    $table->integer('total');\n});\n",
        );
        let mut plugin = Laravel::default();
        let text = "<?php\nnamespace App\\Http\\Controllers;\n\nuse App\\Models\\Order;\n\nclass A\n{\n    public function b(Order $order)\n    {\n        $order->status;\n        $order->total;\n    }\n}\n";
        let d = doc("app/Http/Controllers/A.php", text);
        let found = plugin.definition(&d, at(text, ">status", 2));
        assert_eq!(
            found[0].path, "/project/app/Enums/OrderStatus.php",
            "{found:?}"
        );
        let found = plugin.definition(&d, at(text, ">total", 2));
        assert_eq!(found[0].path, "/project/app/Support/Money.php", "{found:?}");
    }

    #[test]
    fn files_changed_outside_the_editor_refresh_the_index() {
        let host = setup();
        let mut plugin = Laravel::default();
        let text = "<?php\nroute('');\n";
        let d = doc("app/X.php", text);
        let before = plugin.completion(&d, at(text, "('", 2), None);
        assert!(!labels(&before).contains(&"brand.new"));
        host.add_file(
            "routes/web.php",
            &format!("{ROUTES}Route::get('/new', fn () => 1)->name('brand.new');\n"),
        );
        let stale = plugin.completion(&d, at(text, "('", 2), None);
        assert!(!labels(&stale).contains(&"brand.new"));
        plugin.handle_events(
            &[Event::FilesChanged(openidea_plugin::FilesChanged {
                created: Vec::new(),
                modified: vec!["/project/routes/web.php".into()],
                removed: Vec::new(),
            })],
            &host.invocation(),
        );
        let after = plugin.completion(&d, at(text, "('", 2), None);
        assert!(
            labels(&after).contains(&"brand.new"),
            "{:?}",
            labels(&after)
        );
        let many: Vec<String> = (0..MANY_CHANGES + 1)
            .map(|i| format!("/project/app/F{i}.php"))
            .collect();
        plugin.handle_events(
            &[Event::FilesChanged(openidea_plugin::FilesChanged {
                created: many,
                modified: Vec::new(),
                removed: Vec::new(),
            })],
            &host.invocation(),
        );
        let again = plugin.completion(&d, at(text, "('", 2), None);
        assert!(labels(&again).contains(&"brand.new"));
    }

    #[test]
    fn each_window_shows_its_own_laravel_version() {
        let host = setup();
        let mut plugin = Laravel::default();
        let focus = [Event::EditorFocused(Some("/project/routes/web.php".into()))];
        plugin.handle_events(&focus, &host.invocation());
        assert_eq!(host.status_items()[STATUS_ID].text, "Laravel 12.3.0");
        host.add_file(
            "composer.lock",
            "{\"packages\": [{\n  \"name\": \"laravel/framework\",\n  \"version\": \"v13.10.2\"\n}]}",
        );
        plugin.handle_events(&focus, &host.invocation());
        assert_eq!(host.status_items()[STATUS_ID].text, "Laravel 13.10.2");
    }

    #[test]
    fn warming_up_stops_at_the_deadline_and_resumes_later() {
        let _host = setup();
        let mut plugin = Laravel::default();
        let project = crate::project::project_of("/project/routes/web.php").unwrap();
        let spent = std::time::Instant::now();
        assert!(!plugin.cache.warm_until(&project, "/project", spent));
        assert!(plugin.cache.has_framework("/project"));
        assert!(
            RefKind::ALL
                .iter()
                .all(|k| plugin.cache.built_len("/project", *k).is_none())
        );
        assert!(!plugin.warm_up(&project, "/project", std::time::Duration::ZERO));
        assert!(!plugin.facts_ready("/project"));
        assert!(plugin.warm_up(&project, "/project", std::time::Duration::from_secs(60)));
        assert!(plugin.facts_ready("/project"));
        assert!(
            RefKind::ALL
                .iter()
                .all(|k| plugin.cache.built_len("/project", *k).is_some())
        );
    }

    #[test]
    fn slow_artisan_commands_run_in_the_terminal() {
        let host = setup().with_capabilities(&["project.read", "process:php"]);
        let mut plugin = Laravel::default();
        for (id, command) in [
            ("artisan-optimize-clear", "optimize:clear"),
            ("artisan-migrate", "migrate"),
        ] {
            let result =
                openidea_plugin::Plugin::run_command(&mut plugin, id, &host.invocation(), None);
            assert_eq!(result.unwrap(), None);
            let terminals = host.terminals();
            let terminal = terminals.last().unwrap();
            assert_eq!(terminal.title, format!("artisan {command}"));
            assert_eq!(terminal.program, "php");
            assert_eq!(terminal.args, ["artisan", command]);
        }
        assert!(host.process_runs().is_empty());
    }

    #[test]
    fn ignored_files_changed_outside_the_editor_refresh_without_an_event() {
        let host = setup();
        host.add_file(".env", "APP_NAME=Shop\n");
        let mut plugin = Laravel::default();
        let text = "<?php\nenv('');\n";
        let d = doc("app/X.php", text);
        let before = plugin.completion(&d, at(text, "('", 2), None);
        assert!(!labels(&before).contains(&"BRAND_NEW_KEY"));
        host.add_file(".env", "APP_NAME=Shop\nBRAND_NEW_KEY=1\n");
        let after = plugin.completion(&d, at(text, "('", 2), None);
        assert!(
            labels(&after).contains(&"BRAND_NEW_KEY"),
            "{:?}",
            labels(&after)
        );
        host.add_file(".env", "APP_NAME=Shop\nBRAND_NEW_KEY=1\nOTHER_NEW_KEY=2\n");
        plugin.handle_events(
            &[Event::EditorFocused(Some("/project/app/X.php".into()))],
            &host.invocation(),
        );
        let cached = plugin.completion(&d, at(text, "('", 2), None);
        assert!(labels(&cached).contains(&"OTHER_NEW_KEY"));
    }

    #[test]
    fn a_picked_value_replaces_the_whole_string() {
        let _host = setup();
        let mut plugin = Laravel::default();
        let text = "<?php\nreturn redirect()->route('invalid-value');\n";
        let items = plugin.completion(&doc("app/X.php", text), at(text, "invalid", 0), None);
        assert!(!items.is_empty());
        let range = items[0].replace.unwrap();
        assert_eq!(range.start, at(text, "invalid", 0));
        assert_eq!(range.end, at(text, "invalid-value'", 13));
        let rules = "<?php\n$request->validate(['a' => 'required|strin|max:3']);\n";
        let items = plugin.completion(&doc("app/X.php", rules), at(rules, "strin", 2), None);
        let range = items[0].replace.unwrap();
        assert_eq!(range.start, at(rules, "strin", 0));
        assert_eq!(range.end, at(rules, "strin|", 5));
    }

    #[test]
    fn ctrl_click_on_a_cache_key_opens_the_cache_tab_filtered() {
        use openidea_plugin::views::{ViewEvent, Views};
        let host = setup();
        let mut plugin = Laravel::default();
        let text = "<?php\n$total = Cache::get('orders.total');\n";
        let d = doc("app/X.php", text);
        assert!(plugin.definition(&d, at(text, "orders", 2)).is_empty());
        host.add_file(
            "storage/openidea/hub/cache.laravel-hub",
            "{\"section\":\"cache\"}\n",
        );
        let found = plugin.definition(&d, at(text, "orders", 2));
        assert_eq!(
            found[0].path,
            "/project/storage/openidea/hub/cache.laravel-hub"
        );
        host.open_editor(
            "/project/storage/openidea/hub/cache.laravel-hub",
            "plaintext",
            "{\"section\":\"cache\"}\n",
            &[],
        );
        plugin
            .handle(
                "hub",
                ViewEvent::Message(r#"{"type":"hello","instance":"tab1"}"#.into()),
                &host.invocation(),
            )
            .unwrap();
        let (view, message) = host.view_messages().pop().unwrap();
        let message: serde_json::Value = serde_json::from_str(&message).unwrap();
        assert_eq!(view, "hub");
        assert_eq!(message["type"], "navigate");
        assert_eq!(message["id"], "cache");
        assert_eq!(message["cacheKey"], "orders.total");
        assert_eq!(message["instance"], "tab1");
        plugin
            .handle(
                "hub",
                ViewEvent::Message(r#"{"type":"hello","instance":"tab2"}"#.into()),
                &host.invocation(),
            )
            .unwrap();
        let (_, again) = host.view_messages().pop().unwrap();
        assert!(!again.contains("cacheKey"), "the filter is used once");
        host.add_file("storage/openidea/hub/sections", &hubtabs::wanted());
        plugin
            .handle(
                "laravel",
                ViewEvent::Message(
                    r#"{"type":"openeditor","id":"routes","instance":"side"}"#.into(),
                ),
                &host.invocation(),
            )
            .unwrap();
        assert_eq!(
            host.opened_locations().pop().unwrap().0,
            "/project/storage/openidea/hub/routes.laravel-hub"
        );
    }

    #[test]
    fn searches_every_hub_section() {
        use openidea_plugin::views::{ViewEvent, Views};
        let host = setup();
        let mut plugin = Laravel::default();
        let search = |plugin: &mut Laravel, query: &str| {
            plugin
                .handle(
                    "laravel",
                    ViewEvent::Message(
                        serde_json::json!({ "type": "search", "query": query, "instance": "side" })
                            .to_string(),
                    ),
                    &host.invocation(),
                )
                .unwrap();
            let (_, message) = host.view_messages().pop().unwrap();
            serde_json::from_str::<serde_json::Value>(&message).unwrap()
        };
        let found = search(&mut plugin, "users");
        assert_eq!(found["type"], "searchresults");
        assert_eq!(found["instance"], "side");
        let ids: Vec<&str> = found["groups"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|g| g["id"].as_str())
            .collect();
        assert!(
            ids.contains(&"routes") && ids.contains(&"database"),
            "{ids:?}"
        );
        let routes = found["groups"]
            .as_array()
            .unwrap()
            .iter()
            .find(|g| g["id"] == "routes")
            .unwrap();
        assert!(routes["rows"][0]["open"]["path"].is_string());
        let none = search(&mut plugin, "zzzz-nothing");
        assert_eq!(none["groups"].as_array().unwrap().len(), 0);
        let short = search(&mut plugin, "u");
        assert_eq!(short["groups"].as_array().unwrap().len(), 0);
    }

    fn install_laravel_10(host: &MockHost) {
        let base = "vendor/laravel/framework/";
        host.add_file(
            &format!("{base}composer.json"),
            r#"{"autoload": {"psr-4": {"Illuminate\\": "src/Illuminate/"}}}"#,
        );
        host.add_file(
            &format!("{base}src/Illuminate/Validation/Concerns/ValidatesAttributes.php"),
            "<?php\nnamespace Illuminate\\Validation\\Concerns;\n\ntrait ValidatesAttributes\n{\n    public function validateRequired($attribute, $value) {}\n    public function validateString($attribute, $value) {}\n    public function validateExists($attribute, $value, $parameters) {}\n}\n",
        );
        host.add_file(
            &format!("{base}src/Illuminate/Database/Eloquent/Concerns/HasAttributes.php"),
            "<?php\nnamespace Illuminate\\Database\\Eloquent\\Concerns;\n\ntrait HasAttributes\n{\n    protected static $primitiveCastTypes = ['array', 'datetime'];\n}\n",
        );
        host.add_file(
            &format!("{base}src/Illuminate/View/Compilers/BladeCompiler.php"),
            "<?php\nnamespace Illuminate\\View\\Compilers;\n\nclass BladeCompiler\n{\n    use Concerns\\CompilesLoops;\n}\n",
        );
        host.add_file(
            &format!("{base}src/Illuminate/View/Compilers/Concerns/CompilesLoops.php"),
            "<?php\nnamespace Illuminate\\View\\Compilers\\Concerns;\n\ntrait CompilesLoops\n{\n    protected function compileForeach($expression) {}\n    protected function compileEndforeach() {}\n}\n",
        );
    }

    #[test]
    fn follows_the_installed_framework_version() {
        let host = setup();
        install_laravel_10(&host);
        let mut plugin = Laravel::default();
        let text = "<?php\n$request->validate(['email' => 'required|hex_color', 'name' => 's', 'title' => 'strng|required', 'body' => 'requird|exists:users,id']);\n";
        let d = doc("app/X.php", text);
        let first = plugin.completion(&d, at(text, "'s'", 2), None);
        assert_eq!(labels(&first), ["exists", "string"]);
        plugin.handle_events(
            &[Event::FileOpened("/project/app/X.php".into())],
            &host.invocation(),
        );
        let rules = plugin.completion(&d, at(text, "'s'", 2), None);
        assert_eq!(labels(&rules), ["exists", "string"]);
        let problems = plugin.inspect("/project/app/X.php", text);
        let messages: Vec<&str> = problems.iter().map(|p| p.message.as_str()).collect();
        assert!(messages.contains(&"Validation rule 'hex_color' not found"));
        assert!(messages.contains(&"Validation rule 'strng' not found"));
        assert!(messages.contains(&"Validation rule 'requird' not found"));
        assert!(
            !messages
                .iter()
                .any(|m| m.contains("'required'") || m.contains("'exists'"))
        );
        let defs = plugin.definition(&d, at(text, "required|", 2));
        assert!(
            defs.iter()
                .any(|l| l.path.ends_with("ValidatesAttributes.php")),
            "{defs:?}"
        );
        let model = "<?php\nclass User extends Authenticatable\n{\n    protected $cas\n}\n";
        let members = plugin.completion(
            &doc("app/Models/User.php", model),
            at(model, "$cas\n", 4),
            None,
        );
        assert_eq!(labels(&members), ["$casts"]);
        assert!(members[0].insert_text.starts_with("protected $casts = "));
        let blade = "<div>\n    @fore\n</div>\n";
        let directives = plugin.completion(
            &doc("resources/views/home.blade.php", blade),
            at(blade, "@fore", 5),
            None,
        );
        assert_eq!(
            labels(&directives),
            ["@foreach", "@endforeach", "@foreach … @end"]
        );
        let casts = "<?php\nclass Post extends Model\n{\n    protected $casts = ['published_at' => ''];\n}\n";
        let types = plugin.completion(
            &doc("app/Models/Post.php", casts),
            at(casts, "=> '", 4),
            None,
        );
        let types = labels(&types);
        assert!(types.contains(&"datetime") && types.contains(&"array"));
        assert!(!types.contains(&"hashed") && !types.contains(&"encrypted"));
    }

    #[test]
    fn completes_columns_for_new_array_keys() {
        let _host = setup();
        let text = "<?php
return Post::query()->create([
    'title' => ,
    ''
]);
";
        let items = Laravel::default().completion(
            &doc("app/X.php", text),
            at(
                text, "''
", 1,
            ),
            None,
        );
        assert_eq!(labels(&items), ["id", "title"]);
    }

    #[test]
    fn completes_cast_types_and_their_arguments() {
        let _host = setup();
        let text = "<?php\nnamespace App\\Models;\n\nclass Post extends Model\n{\n    protected function casts(): array\n    {\n        return [\n            'title' => 'bool',\n            'body' => 'decimal:',\n            'published_at' => 'datetime:',\n            'secret' => 'encrypted:',\n            '' => 'string',\n        ];\n    }\n}\n";
        let d = doc("app/Models/Post.php", text);
        let mut plugin = Laravel::default();
        let types = plugin.completion(&d, at(text, "'bool'", 1), None);
        let types = labels(&types);
        assert!(
            types.contains(&"boolean")
                && types.contains(&"datetime")
                && types.contains(&"encrypted:array")
                && !types.contains(&"title"),
            "{types:?}"
        );
        let decimals = plugin.completion(&d, at(text, "decimal:", 8), None);
        let decimals = labels(&decimals);
        assert!(decimals.contains(&"2"), "{decimals:?}");
        let formats = plugin.completion(&d, at(text, "datetime:", 9), None);
        let formats = labels(&formats);
        assert!(formats.contains(&"Y-m-d H:i:s"), "{formats:?}");
        let encrypted = plugin.completion(&d, at(text, "encrypted:", 10), None);
        let encrypted = labels(&encrypted);
        assert!(encrypted.contains(&"collection"), "{encrypted:?}");
        let keys = plugin.completion(&d, at(text, "'' =>", 1), None);
        let keys = labels(&keys);
        assert!(keys.contains(&"title"), "{keys:?}");
    }

    #[test]
    fn completes_env_keys_and_values() {
        let _host = setup();
        let mut plugin = Laravel::default();
        let text = "APP_NAME=Laravel\nFILESYSTEM_DISK=\nAPP_DEBUG=t\nAPP_\n";
        let d = doc(".env.example", text);
        let disks = plugin.completion(&d, at(text, "DISK=", 5), None);
        assert_eq!(labels(&disks), ["local", "s3"]);
        let debug = plugin.completion(&d, at(text, "DEBUG=t", 7), None);
        assert_eq!(labels(&debug), ["true"]);
        let keys = plugin.completion(&d, at(text, "APP_\n", 4), None);
        assert!(labels(&keys).contains(&"APP_ENV"));
        assert!(!labels(&keys).contains(&"APP_NAME"));
        assert_eq!(
            keys.iter()
                .find(|i| i.label == "APP_ENV")
                .unwrap()
                .insert_text,
            "APP_ENV="
        );
        let defs = plugin.definition(&d, at(text, "APP_NAME", 2));
        assert_eq!(defs[0].path, "/project/config/app.php");
    }

    #[test]
    fn ignores_projects_that_are_not_laravel() {
        let host = MockHost::install();
        host.add_file("routes/web.php", ROUTES);
        let text = "<?php\nroute('');\n";
        assert!(
            Laravel::default()
                .completion(&doc("x.php", text), at(text, "('", 2), None)
                .is_empty()
        );
    }

    #[test]
    fn finds_related_livewire_and_component_files() {
        assert_eq!(
            related_candidates("app/Livewire/Admin/UserTable.php")[0],
            "resources/views/livewire/admin/user-table.blade.php"
        );
        assert!(
            related_candidates("resources/views/livewire/admin/user-table.blade.php")
                .contains(&"app/Livewire/Admin/UserTable.php".to_owned())
        );
        assert_eq!(
            related_candidates("app/View/Components/Forms/TextInput.php"),
            ["resources/views/components/forms/text-input.blade.php"]
        );
        assert!(related_candidates("app/Models/User.php").is_empty());
    }

    #[test]
    fn a_healthy_project_logs_nothing() {
        let host = setup();
        let mut plugin = Laravel::default();
        plugin.handle_events(
            &[
                Event::FileOpened("/project/routes/web.php".into()),
                Event::FileSaved("/project/app/Models/User.php".into()),
            ],
            &host.invocation(),
        );
        plugin
            .run_command("refresh-index", &host.invocation(), None)
            .unwrap();
        assert_eq!(host.logs(), Vec::new());
    }

    #[test]
    fn failures_are_logged_as_warnings_and_errors() {
        let host = setup().with_capabilities(&["project.read", "process:php"]);
        host.set_setting("phpstanOnSave", "true");
        host.add_file(
            "phpstan.neon",
            "parameters:
    level: 5
",
        );
        host.add_file("vendor/bin/phpstan", "");
        host.on_process("php", |_, _| {
            Ok(openidea_plugin::ProcessOutput {
                status: Some(255),
                stdout: String::new(),
                stderr: "PHP Fatal error: Allowed memory size
"
                .into(),
            })
        });
        let mut plugin = Laravel::default();
        plugin.handle_events(
            &[Event::FileSaved("/project/app/Models/User.php".into())],
            &host.invocation(),
        );
        let err = plugin
            .run_command("nope", &host.invocation(), None)
            .unwrap_err();
        let logs = host.logs();
        assert!(
            logs.contains(&(
                openidea_plugin::LogLevel::Error,
                "phpstan on save: no results for app/Models/User.php: exit code 255
PHP Fatal error: Allowed memory size"
                    .into()
            )),
            "{logs:?}"
        );
        assert!(
            logs.contains(&(
                openidea_plugin::LogLevel::Warn,
                format!("command nope: {err}")
            )),
            "{logs:?}"
        );
        assert!(logs.iter().all(|(level, _)| matches!(
            level,
            openidea_plugin::LogLevel::Warn | openidea_plugin::LogLevel::Error
        )));
    }

    #[test]
    fn indexes_route_config_and_translation_keys_for_find_usages() {
        let host = setup();
        host.add_file(
            "lang/en/messages.php",
            "<?php\nreturn ['welcome' => 'Welcome', 'nav' => ['home' => 'Home']];\n",
        );
        host.add_file(
            "lang/pt_BR/messages.php",
            "<?php\nreturn ['welcome' => 'Bem-vindo'];\n",
        );
        host.add_file(
            "routes/api.php",
            "<?php\nRoute::apiResource('photos', PhotoController::class);\n",
        );
        host.add_file(
            "config/contact.php",
            "<?php\nreturn ['mail' => ['from' => 'test@example.invalid']];\n",
        );
        let page = "<?php\nclass Page\n{\n    public function show()\n    {\n        route('admin.users.index');\n        route('photos.index');\n        config('app.name');\n        config('queue.default');\n        config('contact.mail');\n        config('contact.mail.from');\n        __('messages.nav.home');\n        return to_route('home');\n    }\n}\n";
        host.add_file("app/Http/Controllers/Page.php", page);
        let mut plugin = Laravel::default();
        let spans =
            |edges: &[openidea_plugin::indexing::Anchor], text: &str| -> Vec<(String, String)> {
                edges
                    .iter()
                    .map(|a| {
                        let line = text
                            .lines()
                            .nth(a.range.start.line as usize)
                            .unwrap_or_default();
                        let s = a.range.start.character as usize;
                        let e = a.range.end.character as usize;
                        (a.key.clone(), line.get(s..e).unwrap_or_default().to_owned())
                    })
                    .collect()
            };
        let used = plugin.key_edges("/project/app/Http/Controllers/Page.php", page);
        assert!(used.definitions.is_empty());
        assert_eq!(
            spans(&used.references, page),
            [
                (
                    "laravel-route#admin.users.index".to_owned(),
                    "index".to_owned()
                ),
                ("laravel-config#app.name".to_owned(), "name".to_owned()),
                ("laravel-config#contact.mail".to_owned(), "mail".to_owned()),
                ("laravel-config#contact.mail".to_owned(), "mail".to_owned()),
                (
                    "laravel-config#contact.mail.from".to_owned(),
                    "from".to_owned()
                ),
                ("laravel-trans#messages.nav".to_owned(), "nav".to_owned()),
                (
                    "laravel-trans#messages.nav.home".to_owned(),
                    "home".to_owned()
                ),
                ("laravel-route#home".to_owned(), "home".to_owned()),
            ],
            "resource routes and keys only in vendor/ are left out; a parent key is \
             anchored inside its children, so renaming it reaches them"
        );
        let routes = plugin.key_edges("/project/routes/web.php", ROUTES);
        assert_eq!(
            spans(&routes.definitions, ROUTES),
            [
                ("laravel-route#home".to_owned(), "home".to_owned()),
                (
                    "laravel-route#admin.users.index".to_owned(),
                    "index".to_owned()
                ),
            ]
        );
        let config = "<?php
return [
    'name' => env('APP_NAME', 'Laravel'),
    'env' => 'local',
];
";
        let defs = plugin.key_edges("/project/config/app.php", config);
        assert_eq!(
            spans(&defs.definitions, config),
            [
                ("laravel-config#app.name".to_owned(), "name".to_owned()),
                ("laravel-config#app.env".to_owned(), "env".to_owned()),
            ]
        );
        let lang = "<?php\nreturn ['welcome' => 'Bem-vindo'];\n";
        let defs = plugin.key_edges("/project/lang/pt_BR/messages.php", lang);
        assert_eq!(
            spans(&defs.definitions, lang),
            [(
                "laravel-trans#messages.welcome".to_owned(),
                "welcome".to_owned()
            )]
        );
        assert!(defs.references.is_empty());
    }

    #[test]
    fn hovers_on_routes_config_and_translations() {
        let host = setup();
        host.add_file(
            "lang/en/messages.php",
            "<?php\nreturn ['welcome' => 'Welcome'];\n",
        );
        host.add_file("app/Http/Controllers/UsersController.php", CONTROLLER);
        let mut plugin = Laravel::default();
        let hover = |plugin: &mut Laravel, path: &str, text: &str, needle: &str| {
            let at = text.find(needle).expect("needle") + 1;
            let d = doc(path, text);
            let pos = openidea_plugin::text::position(text, at);
            plugin.hover(&d, pos).map(|h| h.markdown)
        };
        let page = "<?php\nroute('admin.users.index');\nconfig('app.env');\n__('messages.welcome');\nview('nope.missing');\n$x = 'admin.users.index';\n";
        let route = hover(
            &mut plugin,
            "app/Http/Controllers/Page.php",
            page,
            "admin.users.index'",
        )
        .unwrap();
        assert!(
            route.starts_with("**Route** `admin.users.index`"),
            "{route}"
        );
        assert!(route.contains("→ `UsersController@__invoke`"), "{route}");
        assert!(
            route.contains("`GET /users` · `routes/web.php:4`"),
            "{route}"
        );
        let config = hover(
            &mut plugin,
            "app/Http/Controllers/Page.php",
            page,
            "app.env",
        )
        .unwrap();
        assert_eq!(
            config,
            "**Config** `app.env`\n\n- `'local'` · `config/app.php:4`"
        );
        let trans = hover(
            &mut plugin,
            "app/Http/Controllers/Page.php",
            page,
            "messages.welcome",
        )
        .unwrap();
        assert!(
            trans.contains("`en: 'Welcome'` · `lang/en/messages.php:2`"),
            "{trans}"
        );
        assert_eq!(
            hover(
                &mut plugin,
                "app/Http/Controllers/Page.php",
                page,
                "nope.missing"
            ),
            None
        );
        assert_eq!(
            hover(&mut plugin, "app/Http/Controllers/Page.php", page, "$x"),
            None
        );
        let blade = "<a href=\"{{ route('home') }}\">x</a>\n";
        let home = hover(&mut plugin, "resources/views/nav.blade.php", blade, "home").unwrap();
        assert!(home.starts_with("**Route** `home`"), "{home}");
    }

    #[test]
    fn related_links_never_share_a_range_with_renamable_keys() {
        let host = setup();
        host.add_file("app/Http/Controllers/UsersController.php", CONTROLLER);
        let test = "<?php\nit('lists', function () {\n    $this->get(route('home'));\n    $this->get(route('admin.users.index'))->assertOk();\n    $this->get('/users');\n});\n";
        host.add_file("tests/Feature/UsersTest.php", test);
        let mut plugin = Laravel::default();
        for (path, text) in [
            ("/project/routes/web.php", ROUTES),
            ("/project/tests/Feature/UsersTest.php", test),
        ] {
            let keys = plugin.key_edges(path, text);
            let anchors: Vec<_> = keys.definitions.iter().chain(&keys.references).collect();
            assert!(!anchors.is_empty(), "{path}");
            let related = plugin.related_edges(path, text);
            for link in &related.definitions {
                for anchor in &anchors {
                    let (a, b) = (link.range, anchor.range);
                    let overlap = (a.start.line, a.start.character) < (b.end.line, b.end.character)
                        && (b.start.line, b.start.character) < (a.end.line, a.end.character);
                    assert!(!overlap, "{path}: {} overlaps {}", link.key, anchor.key);
                }
            }
        }
    }

    #[test]
    fn inlay_hints_show_routes_config_and_translations() {
        let host = setup();
        host.add_file("app/Http/Controllers/UsersController.php", CONTROLLER);
        host.add_file(
            "lang/en/messages.php",
            "<?php\nreturn ['welcome' => 'Welcome'];\n",
        );
        let mut plugin = Laravel::default();
        let labels = |plugin: &mut Laravel, path: &str, text: &str| -> Vec<(u32, String)> {
            let d = doc(path, text);
            let all = Range::new(Position::new(0, 0), Position::new(10_000, 0));
            plugin
                .inlay_hints(&d, all)
                .into_iter()
                .map(|h| (h.position.line, h.label))
                .collect()
        };
        let routes = labels(&mut plugin, "routes/web.php", ROUTES);
        assert_eq!(
            routes,
            [(3, "GET /users · admin.users.index".to_owned())],
            "only routes a group changes"
        );
        let controller = labels(
            &mut plugin,
            "app/Http/Controllers/UsersController.php",
            CONTROLLER,
        );
        assert_eq!(
            controller,
            [
                (3, "GET /users".to_owned()),
                (5, "= env('APP_NAME')".to_owned()),
                (8, "POST /users".to_owned())
            ]
        );
        let page = "<?php\nroute('admin.users.index');\nconfig('app.env');\nconfig('app.name');\n__('messages.welcome');\nconfig('app.nope');\n";
        assert_eq!(
            labels(&mut plugin, "app/Http/Controllers/Page.php", page),
            [
                (1, "GET /users".to_owned()),
                (2, "= 'local'".to_owned()),
                (3, "= env('APP_NAME')".to_owned()),
                (4, "= 'Welcome'".to_owned()),
            ]
        );
        let visible = Range::new(Position::new(2, 0), Position::new(2, 99));
        let d = doc("app/Http/Controllers/Page.php", page);
        assert_eq!(plugin.inlay_hints(&d, visible).len(), 1);
        host.set_setting("inlayConfig", "false");
        assert_eq!(
            labels(&mut plugin, "app/Http/Controllers/Page.php", page),
            [(1, "GET /users".to_owned()), (4, "= 'Welcome'".to_owned())]
        );
        let blade =
            "<a href=\"{{ route('admin.users.index') }}\">{{ __('messages.welcome') }}</a>\n";
        assert_eq!(
            labels(&mut plugin, "resources/views/nav.blade.php", blade),
            [(0, "GET /users".to_owned()), (0, "= 'Welcome'".to_owned())]
        );
    }

    #[test]
    fn reports_and_creates_what_strings_point_to_but_does_not_exist() {
        use openidea_plugin::file_actions::{FileActions, FileOperation};
        let host = setup();
        host.add_file(
            "composer.json",
            "{\"require\": {\"laravel/framework\": \"^12.0\", \"livewire/livewire\": \"^3.0\", \"inertiajs/inertia-laravel\": \"^2.0\"}, \"autoload\": {\"psr-4\": {\"App\\\\\": \"app/\"}}}",
        );
        host.add_file(
            "vendor/composer/installed.json",
            "{\"packages\": [{\"name\": \"livewire/livewire\", \"version\": \"v3.6.0\"}]}",
        );
        host.add_file(
            "vendor/laravel/framework/config/cors.php",
            "<?php\nreturn ['paths' => ['api/*'], 'max_age' => 0];\n",
        );
        host.add_file("resources/js/Pages/Home.vue", "<template></template>\n");
        host.add_file("app/Http/Controllers/UsersController.php", CONTROLLER);
        let mut plugin = Laravel::default();
        let codes = |plugin: &mut Laravel, path: &str, text: &str| -> Vec<(String, String)> {
            plugin
                .inspect(&format!("/project/{path}"), text)
                .into_iter()
                .filter(|d| {
                    d.code.as_deref().is_some_and(|c| {
                        c.contains("config")
                            || c.contains("livewire")
                            || c.contains("inertia")
                            || c.contains("controller")
                            || c.contains("unknown-view")
                    })
                })
                .map(|d| (d.code.unwrap_or_default(), d.message))
                .collect()
        };
        let page = "<?php\nconfig('app.nope');\nconfig('app.env');\nconfig('cors.paths');\nconfig('cors.nope');\nconfig('sanctum.guard');\nInertia::render('Missing/Page');\nInertia::render('Home');\n@livewire('counter');\nview('orders.missing');\n";
        assert_eq!(
            codes(&mut plugin, "app/Http/Controllers/Page.php", page),
            [
                (
                    "laravel.unknown-config-key".to_owned(),
                    "Config key 'app.nope' not found".to_owned()
                ),
                (
                    "laravel.unknown-config-key".to_owned(),
                    "Config key 'cors.nope' not found".to_owned()
                ),
                (
                    "laravel.unknown-inertia-page".to_owned(),
                    "Inertia page 'Missing/Page' not found".to_owned()
                ),
                (
                    "laravel.unknown-livewire-component".to_owned(),
                    "Livewire component 'counter' not found".to_owned()
                ),
                (
                    "laravel.unknown-view".to_owned(),
                    "View 'orders.missing' not found".to_owned()
                ),
            ]
        );
        let blade = "<div>\n    <livewire:user-table />\n</div>\n";
        assert_eq!(
            codes(&mut plugin, "resources/views/home.blade.php", blade),
            [(
                "laravel.unknown-livewire-component".to_owned(),
                "Livewire component 'user-table' not found".to_owned()
            )]
        );
        let routes = "<?php\nRoute::get('/users', UsersController::class);\nRoute::get('/report', [UsersController::class, 'report']);\nRoute::resource('people', UsersController::class)->only(['store', 'destroy']);\n";
        assert_eq!(
            codes(&mut plugin, "routes/web.php", routes),
            [
                (
                    "laravel.missing-controller-method".to_owned(),
                    "Method UsersController::report() not found".to_owned()
                ),
                (
                    "laravel.missing-controller-method".to_owned(),
                    "Method UsersController::destroy() not found".to_owned()
                ),
            ]
        );

        let all = |text: &str, needle: &str| {
            let at = text.find(needle).unwrap() + 1;
            let p = openidea_plugin::text::position(text, at);
            Range::new(p, p)
        };
        let resolve = |plugin: &mut Laravel, path: &str, text: &str, needle: &str| {
            let d = doc(path, text);
            let actions = plugin.file_actions(&d, all(text, needle));
            let action = actions
                .into_iter()
                .find(|a| a.title.starts_with("Create"))
                .expect("a create action");
            let title = action.title.clone();
            (title, plugin.resolve_file_action(&d, action).unwrap())
        };
        let (title, view) = resolve(
            &mut plugin,
            "app/Http/Controllers/Page.php",
            page,
            "orders.missing",
        );
        assert_eq!(
            title,
            "Create view 'orders.missing' (resources/views/orders/missing.blade.php)"
        );
        assert!(
            matches!(view.operations.as_slice(), [FileOperation::Create { path, .. }] if path == "resources/views/orders/missing.blade.php")
        );
        let (_, lw) = resolve(
            &mut plugin,
            "resources/views/home.blade.php",
            blade,
            "user-table",
        );
        let paths: Vec<&str> = lw
            .operations
            .iter()
            .map(|o| match o {
                FileOperation::Create { path, .. } => path.as_str(),
                _ => "",
            })
            .collect();
        assert_eq!(
            paths,
            [
                "app/Livewire/UserTable.php",
                "resources/views/livewire/user-table.blade.php"
            ]
        );
        assert_eq!(lw.open.as_deref(), Some("app/Livewire/UserTable.php"));
        let (_, page_action) = resolve(
            &mut plugin,
            "app/Http/Controllers/Page.php",
            page,
            "Missing/Page",
        );
        assert!(
            matches!(page_action.operations.as_slice(), [FileOperation::Create { path, .. }] if path == "resources/js/Pages/Missing/Page.vue")
        );
        let (title, methods) = resolve(&mut plugin, "routes/web.php", routes, "people");
        assert_eq!(title, "Create UsersController::destroy()");
        let [(path, edits)] = methods.edits.as_slice() else {
            panic!("{:?}", methods.edits)
        };
        assert_eq!(path, "app/Http/Controllers/UsersController.php");
        assert!(
            edits
                .iter()
                .any(|e| e.text.contains("public function destroy(string $id)")),
            "{edits:?}"
        );
        assert!(
            plugin
                .file_actions(
                    &doc("app/Http/Controllers/Page.php", page),
                    all(page, "app.env")
                )
                .iter()
                .all(|a| !a.title.starts_with("Create"))
        );

        // `Request` already names the facade: a second `use … Request;` would
        // not compile, so the new method spells the HTTP request in full.
        host.add_file(
            "app/Http/Controllers/Controller.php",
            "<?php\n\nnamespace App\\Http\\Controllers;\n\nabstract class Controller\n{\n}\n",
        );
        host.add_file(
            "app/Http/Controllers/PhotoController.php",
            "<?php\n\nnamespace App\\Http\\Controllers;\n\nuse Illuminate\\Support\\Facades\\Request;\n\nclass PhotoController extends Controller\n{\n    public function index()\n    {\n        return Request::input('q');\n    }\n}\n",
        );
        let photos = "<?php\nRoute::get('/photos', [PhotoController::class, 'index']);\nRoute::post('/photos', [PhotoController::class, 'store']);\n";
        let mut fresh = Laravel::default();
        assert_eq!(
            codes(&mut fresh, "routes/web.php", photos),
            [(
                "laravel.missing-controller-method".to_owned(),
                "Method PhotoController::store() not found".to_owned()
            )]
        );
        let (title, store) = resolve(&mut fresh, "routes/web.php", photos, "'store'");
        assert_eq!(title, "Create PhotoController::store()");
        let [(path, edits)] = store.edits.as_slice() else {
            panic!("{:?}", store.edits)
        };
        assert_eq!(path, "app/Http/Controllers/PhotoController.php");
        assert!(edits.iter().all(|e| !e.text.contains("use ")), "{edits:?}");
        assert!(
            edits.iter().any(|e| e
                .text
                .contains("public function store(\\Illuminate\\Http\\Request $request)")),
            "{edits:?}"
        );

        host.add_file(
            "vendor/composer/installed.json",
            "{\"packages\": [{\"name\": \"livewire/livewire\", \"version\": \"v4.0.1\"}]}",
        );
        let mut fresh = Laravel::default();
        assert!(
            codes(&mut fresh, "resources/views/home.blade.php", blade).is_empty(),
            "Livewire 4 is not checked"
        );
        host.set_setting("unknownConfigInspection", "false");
        assert!(
            !codes(&mut fresh, "app/Http/Controllers/Page.php", page)
                .iter()
                .any(|(c, _)| c.contains("config"))
        );
    }

    #[test]
    fn creating_a_missing_file_refreshes_the_warnings_that_pointed_to_it() {
        let host = setup();
        host.add_file(
            "composer.json",
            "{\"require\": {\"laravel/framework\": \"^12.0\", \"livewire/livewire\": \"^3.0\"}}",
        );
        host.add_file(
            "vendor/composer/installed.json",
            "{\"packages\": [{\"name\": \"livewire/livewire\", \"version\": \"v3.6.0\"}]}",
        );
        let blade = "<livewire:user-table />\n";
        host.add_file("resources/views/home.blade.php", blade);
        let page = "<?php\nreturn view('orders.missing');\n";
        host.add_file("app/Http/Controllers/Page.php", page);
        let mut plugin = Laravel::default();
        let warnings = |host: &MockHost, path: &str| -> Vec<String> {
            host.diagnostics()
                .get(&format!("/project/{path}"))
                .map(|d| d.iter().map(|x| x.message.clone()).collect())
                .unwrap_or_default()
        };
        plugin.handle_events(
            &[Event::FileOpened(
                "/project/resources/views/home.blade.php".into(),
            )],
            &host.invocation(),
        );
        assert_eq!(
            warnings(&host, "resources/views/home.blade.php"),
            ["Livewire component 'user-table' not found"]
        );
        plugin.code_actions(
            &doc("app/Http/Controllers/Page.php", page),
            Range::default(),
        );
        assert!(
            plugin
                .live
                .contains_key("/project/app/Http/Controllers/Page.php")
        );

        host.add_file(
            "app/Livewire/UserTable.php",
            "<?php\nnamespace App\\Livewire;\nclass UserTable extends Component {}\n",
        );
        host.add_file("resources/views/orders/missing.blade.php", "<div></div>\n");
        plugin.handle_events(
            &[Event::FilesChanged(openidea_plugin::FilesChanged {
                created: vec![
                    "/project/app/Livewire/UserTable.php".into(),
                    "/project/resources/views/orders/missing.blade.php".into(),
                ],
                modified: vec![],
                removed: vec![],
            })],
            &host.invocation(),
        );
        assert!(warnings(&host, "resources/views/home.blade.php").is_empty());
        assert!(
            plugin.live.is_empty(),
            "open PHP files are inspected again on the next request"
        );
        plugin.code_actions(
            &doc("app/Http/Controllers/Page.php", page),
            Range::default(),
        );
        assert!(
            !warnings(&host, "app/Http/Controllers/Page.php")
                .iter()
                .any(|w| w.contains("orders.missing"))
        );
    }

    #[test]
    fn definition_jumps_from_container_resolved_method_call() {
        let host = setup();
        host.add_file(
            "composer.json",
            r#"{"require":{"laravel/framework":"^11.0"},"autoload":{"psr-4":{"App\\":"app/"}}}"#,
        );
        host.add_file(
            "app/Services/OrderService.php",
            "<?php\nnamespace App\\Services;\nclass OrderService\n{\n    public function fulfill(string $sn): void {}\n}\n",
        );
        let caller = "<?php\nnamespace App\\Http\\Controllers;\nuse App\\Services\\OrderService;\nclass OrderController\n{\n    public function store()\n    {\n        return app(OrderService::class)->fulfill('A1');\n    }\n}\n";
        let d = doc("app/Http/Controllers/OrderController.php", caller);
        let found = Laravel::default().definition(&d, at(caller, "fulfill", 2));
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].path, "/project/app/Services/OrderService.php");
        assert_eq!(found[0].range.start.line, 4);
    }

    #[test]
    fn module_routes_and_controllers_navigate_both_ways() {
        use openidea_plugin::indexing::{Document as IndexDoc, DocumentIndexer};

        let host = setup();
        host.add_file(
            "composer.json",
            r#"{"require": {"laravel/framework": "^11.0", "nwidart/laravel-modules": "^10.0"}, "autoload": {"psr-4": {"App\\": "app/", "Modules\\": "Modules/"}}}"#,
        );
        host.add_file(
            "modules_statuses.json",
            r#"{"Billing": true, "Legacy": false}"#,
        );
        host.add_file(
            "Modules/Billing/Providers/RouteServiceProvider.php",
            "<?php\nnamespace Modules\\Billing\\Providers;\nclass RouteServiceProvider {\n    protected $moduleNamespace = 'Modules\\\\Billing\\\\Http\\\\Controllers';\n}\n",
        );
        let route_src = "<?php\nuse Illuminate\\Support\\Facades\\Route;\nuse Modules\\Billing\\Http\\Controllers\\InvoiceController;\n\nRoute::post('billing/invoices/list', 'InvoiceController@list');\nRoute::get('billing/invoices/{id}', [InvoiceController::class, 'show']);\n";
        let ctrl_src = "<?php\nnamespace Modules\\Billing\\Http\\Controllers;\n\nuse Illuminate\\Http\\Request;\n\nclass InvoiceController\n{\n    public function list(Request $request)\n    {\n        return [];\n    }\n\n    public function show()\n    {\n        return [];\n    }\n}\n";
        host.add_file("Modules/Billing/Routes/api.php", route_src);
        host.add_file(
            "Modules/Billing/Http/Controllers/InvoiceController.php",
            ctrl_src,
        );
        host.add_file("vendor/example/pkg/Foo.php", "<?php\nclass Foo {}\n");

        let mut plugin = Laravel::default();

        // Route string action -> controller class (before @) and method (after @).
        let class_pos = at(route_src, "InvoiceController@list", 4);
        let class_locs =
            plugin.definition(&doc("Modules/Billing/Routes/api.php", route_src), class_pos);
        assert_eq!(class_locs.len(), 1);
        assert_eq!(
            class_locs[0].path,
            "/project/Modules/Billing/Http/Controllers/InvoiceController.php"
        );
        assert_eq!(class_locs[0].range.start.line, 5);

        let method_pos = at(route_src, "@list", 2);
        let method_locs = plugin.definition(
            &doc("Modules/Billing/Routes/api.php", route_src),
            method_pos,
        );
        assert_eq!(method_locs.len(), 1);
        assert_eq!(
            method_locs[0].path,
            "/project/Modules/Billing/Http/Controllers/InvoiceController.php"
        );
        assert_eq!(method_locs[0].range.start.line, 7);

        // Controller method name -> route URI, without hijacking parameter types.
        let ctrl_method_pos = at(ctrl_src, "list(", 2);
        let route_locs = plugin.definition(
            &doc(
                "Modules/Billing/Http/Controllers/InvoiceController.php",
                ctrl_src,
            ),
            ctrl_method_pos,
        );
        assert_eq!(route_locs.len(), 1);
        assert_eq!(
            route_locs[0].path,
            "/project/Modules/Billing/Routes/api.php"
        );
        assert_eq!(route_locs[0].range.start.line, 4);

        let param_pos = at(ctrl_src, "Request $request", 2);
        assert!(
            plugin
                .definition(
                    &doc(
                        "Modules/Billing/Http/Controllers/InvoiceController.php",
                        ctrl_src
                    ),
                    param_pos,
                )
                .is_empty(),
            "controller parameter type must not be hijacked to route file"
        );

        // No duplicate LineMarker alongside the Related gutter icon.
        assert!(
            plugin
                .line_markers(&doc(
                    "Modules/Billing/Http/Controllers/InvoiceController.php",
                    ctrl_src
                ))
                .is_empty()
        );

        // DocumentIndexer emits Related markers/definitions AND laravel-action# definitions/references.
        let ctrl_edges = DocumentIndexer::index(
            &mut plugin,
            &IndexDoc {
                path: "/project/Modules/Billing/Http/Controllers/InvoiceController.php".into(),
                text: ctrl_src.into(),
                symbols: Vec::new(),
            },
        );
        let route_edges = DocumentIndexer::index(
            &mut plugin,
            &IndexDoc {
                path: "/project/Modules/Billing/Routes/api.php".into(),
                text: route_src.into(),
                symbols: Vec::new(),
            },
        );
        let list_related = "laravel-related#action:Modules\\Billing\\Http\\Controllers\\InvoiceController@list|routes";
        let list_action =
            "laravel-action#Modules\\Billing\\Http\\Controllers\\InvoiceController@list";
        let show_action =
            "laravel-action#Modules\\Billing\\Http\\Controllers\\InvoiceController@show";

        assert!(ctrl_edges.markers.iter().any(|a| a.key == list_related));
        assert!(
            route_edges
                .definitions
                .iter()
                .any(|a| a.key == list_related)
        );

        assert!(ctrl_edges.definitions.iter().any(|a| a.key == list_action));
        assert!(!ctrl_edges.references.iter().any(|a| a.key == list_action));
        assert!(route_edges.references.iter().any(|a| a.key == list_action));
        assert!(route_edges.references.iter().any(|a| a.key == show_action));
        assert!(!route_edges.definitions.iter().any(|a| a.key == list_action));

        // Non-config vendor files are skipped immediately by DocumentIndexer.
        let vendor_edges = DocumentIndexer::index(
            &mut plugin,
            &IndexDoc {
                path: "/project/vendor/example/pkg/Foo.php".into(),
                text: "<?php\nclass Foo {}\n".into(),
                symbols: Vec::new(),
            },
        );
        assert!(vendor_edges.definitions.is_empty());
        assert!(vendor_edges.references.is_empty());
        assert!(vendor_edges.markers.is_empty());
    }

    #[test]
    fn container_method_calls_index_definitions_and_references_with_inheritance() {
        use openidea_plugin::indexing::{Document as IndexDoc, DocumentIndexer};

        let host = setup();
        host.add_file(
            "composer.json",
            r#"{"require":{"laravel/framework":"^11.0","nwidart/laravel-modules":"^10.0"},"autoload":{"psr-4":{"App\\":"app/"}}}"#,
        );
        let svc_src = "<?php\nnamespace App\\Services;\nclass OrderService\n{\n    public function fulfill(string $sn): void {}\n}\n";
        let ctrl_src = "<?php\nnamespace App\\Http\\Controllers;\nuse App\\Services\\OrderService;\nuse Modules\\Billing\\Services\\InvoiceService;\nclass OrderController\n{\n    public function store()\n    {\n        app(OrderService::class)->fulfill('A1');\n        $svc = app(OrderService::class);\n        $svc->Fulfill('A2');\n        app(InvoiceService::class)->charge();\n        app(InvoiceService::class)->writeAudit();\n    }\n}\n";
        let base_src = "<?php\nnamespace Modules\\Billing\\Services;\nuse Modules\\Billing\\Traits\\Auditable;\nabstract class BaseBilling\n{\n    use Auditable;\n    public function charge(): void {}\n}\n";
        let trait_src = "<?php\nnamespace Modules\\Billing\\Traits;\ntrait Auditable\n{\n    public function writeAudit(): void {}\n}\n";
        let inv_src = "<?php\nnamespace Modules\\Billing\\Services;\nclass InvoiceService extends BaseBilling {}\n";

        host.add_file("app/Services/OrderService.php", svc_src);
        host.add_file("app/Http/Controllers/OrderController.php", ctrl_src);
        host.add_file("Modules/Billing/Services/BaseBilling.php", base_src);
        host.add_file("Modules/Billing/Traits/Auditable.php", trait_src);
        host.add_file("Modules/Billing/Services/InvoiceService.php", inv_src);

        let mut plugin = Laravel::default();
        let index = |plugin: &mut Laravel, rel: &str, text: &str| {
            DocumentIndexer::index(
                plugin,
                &IndexDoc {
                    path: format!("/project/{rel}"),
                    text: text.into(),
                    symbols: Vec::new(),
                },
            )
        };

        let svc_edges = index(&mut plugin, "app/Services/OrderService.php", svc_src);
        let base_edges = index(
            &mut plugin,
            "Modules/Billing/Services/BaseBilling.php",
            base_src,
        );
        let trait_edges = index(
            &mut plugin,
            "Modules/Billing/Traits/Auditable.php",
            trait_src,
        );
        let ctrl_edges = index(
            &mut plugin,
            "app/Http/Controllers/OrderController.php",
            ctrl_src,
        );

        let fulfill_key = "laravel-container-method#App\\Services\\OrderService::fulfill";
        let charge_inv_key =
            "laravel-container-method#Modules\\Billing\\Services\\InvoiceService::charge";
        let charge_base_key =
            "laravel-container-method#Modules\\Billing\\Services\\BaseBilling::charge";
        let audit_trait_key =
            "laravel-container-method#Modules\\Billing\\Traits\\Auditable::writeaudit";

        assert!(svc_edges.definitions.iter().any(|a| a.key == fulfill_key));
        assert!(
            base_edges
                .definitions
                .iter()
                .any(|a| a.key == charge_base_key)
        );
        assert!(
            trait_edges
                .definitions
                .iter()
                .any(|a| a.key == audit_trait_key)
        );

        let fulfill_refs: Vec<u32> = ctrl_edges
            .references
            .iter()
            .filter(|a| a.key == fulfill_key)
            .map(|a| a.range.start.line)
            .collect();
        assert_eq!(fulfill_refs, [8, 10]);

        assert!(
            ctrl_edges
                .references
                .iter()
                .any(|a| a.key == charge_inv_key)
        );
        assert!(
            ctrl_edges
                .references
                .iter()
                .any(|a| a.key == charge_base_key)
        );
        assert!(
            ctrl_edges
                .references
                .iter()
                .any(|a| a.key == audit_trait_key)
        );
    }

    #[test]
    fn completion_suggests_container_resolved_methods_and_properties() {
        use openidea_plugin::providers::CompletionKind;

        let host = setup();
        host.add_file(
            "composer.json",
            r#"{"require":{"laravel/framework":"^11.0","nwidart/laravel-modules":"^10.0"},"autoload":{"psr-4":{"App\\":"app/"}}}"#,
        );
        host.add_file(
            "app/Services/OrderService.php",
            "<?php\nnamespace App\\Services;\nclass OrderService\n{\n    public string $channel = 'web';\n    public function fulfill(string $sn): void {}\n    public function cancel(int $id): bool { return true; }\n}\n",
        );
        host.add_file(
            "Modules/Billing/Services/BaseBilling.php",
            "<?php\nnamespace Modules\\Billing\\Services;\nuse Modules\\Billing\\Traits\\Auditable;\nabstract class BaseBilling\n{\n    use Auditable;\n    public function charge(int $amount): void {}\n}\n",
        );
        host.add_file(
            "Modules/Billing/Traits/Auditable.php",
            "<?php\nnamespace Modules\\Billing\\Traits;\ntrait Auditable\n{\n    public function writeAudit(): void {}\n}\n",
        );
        host.add_file(
            "Modules/Billing/Services/InvoiceService.php",
            "<?php\nnamespace Modules\\Billing\\Services;\nclass InvoiceService extends BaseBilling {}\n",
        );

        let mut plugin = Laravel::default();

        let direct = "<?php\nuse App\\Services\\OrderService;\napp(OrderService::class)->";
        let items = plugin.completion(
            &doc("app/Http/Controllers/OrderController.php", direct),
            position(direct, direct.len()),
            Some(">"),
        );
        let fulfill = items
            .iter()
            .find(|i| i.label == "fulfill")
            .expect("fulfill method");
        assert_eq!(fulfill.kind, Some(CompletionKind::Method));
        assert_eq!(fulfill.insert_text, "fulfill($0)");
        assert_eq!(fulfill.detail.as_deref(), Some("(string $sn): void"));
        assert!(items.iter().any(|i| i.label == "channel"));
        assert!(items.iter().any(|i| i.label == "cancel"));

        let filtered = "<?php\nuse App\\Services\\OrderService;\napp(OrderService::class)->ful";
        let at_pos = position(filtered, filtered.len());
        let items = plugin.completion(
            &doc("app/Http/Controllers/OrderController.php", filtered),
            at_pos,
            None,
        );
        assert_eq!(labels(&items), ["fulfill"]);
        assert_eq!(
            items[0].replace,
            Some(Range::new(position(filtered, filtered.len() - 3), at_pos))
        );

        let var_src = "<?php\nuse Modules\\Billing\\Services\\InvoiceService;\n$svc = app(InvoiceService::class);\n$svc->";
        let items = plugin.completion(
            &doc("app/Http/Controllers/OrderController.php", var_src),
            position(var_src, var_src.len()),
            Some(">"),
        );
        let names = labels(&items);
        assert!(names.contains(&"charge"));
        assert!(names.contains(&"writeAudit"));
    }

    #[test]
    fn model_query_first_get_foreach_and_non_standard_paths_work() {
        let host = setup();
        host.add_file(
            "composer.json",
            r#"{"require":{"laravel/framework":"^11.0"},"autoload":{"psr-4":{"App\\":"app/"}}}"#,
        );
        host.add_file(
            "app/Traits/HasImageUrl.php",
            "<?php\nnamespace App\\Traits;\ntrait HasImageUrl\n{\n    public function cdnUrl(): string { return ''; }\n}\n",
        );
        host.add_file(
            "app/Entities/ProductImage.php",
            "<?php\nnamespace App\\Entities;\nuse App\\Traits\\HasImageUrl;\nuse Illuminate\\Database\\Eloquent\\Model;\n/**\n * @property int $id\n * @property string $url\n */\nclass ProductImage extends Model\n{\n    use HasImageUrl;\n    protected $fillable = ['url', 'sort_order'];\n    public function fullUrl(bool $thumb = false): string { return ''; }\n    public function scopeActive($query) { return $query; }\n}\n",
        );

        let mut plugin = Laravel::default();
        let src = r#"<?php
namespace App\Http\Controllers;

use App\Entities\ProductImage;

class ProductController
{
    public function show()
    {
        $res = ProductImage::query()
            ->where(function ($q) {
                $q->where('id', 1);
            })
            ->first();
        $res->fullUrl();
        $res->

        $list = ProductImage::query()
            ->where(function ($q) {
                $q->where('sort_order', '>', 0);
            })
            ->get();
        foreach ($list as $a) {
            $a->url;
            $a->
        }

        $q = ProductImage::query();
        $split = $q->first();
        $split->

        foreach (ProductImage::query()->get() as $direct) {
            $direct->
        }
    }
}
"#;
        let d = doc("app/Http/Controllers/ProductController.php", src);

        for needle in ["$res->\n", "$a->\n", "$split->\n", "$direct->\n"] {
            let off = src.find(needle).unwrap() + needle.len() - 1;
            let got = plugin.completion(&d, position(src, off), Some(">"));
            let names = labels(&got);
            assert!(names.contains(&"id"), "{needle}: {names:?}");
            assert!(names.contains(&"url"), "{needle}: {names:?}");
            assert!(names.contains(&"sort_order"), "{needle}: {names:?}");
            assert!(names.contains(&"fullUrl"), "{needle}: {names:?}");
            assert!(names.contains(&"cdnUrl"), "{needle}: {names:?}");
            assert!(!names.contains(&"scopeActive"), "{needle}: {names:?}");
        }

        let method_def = plugin.definition(&d, at(src, "fullUrl()", 2));
        assert_eq!(method_def.len(), 1);
        assert_eq!(method_def[0].path, "/project/app/Entities/ProductImage.php");
        assert_eq!(method_def[0].range.start.line, 12);

        let prop_def = plugin.definition(&d, at(src, "->url;", 3));
        assert_eq!(prop_def.len(), 1);
        assert_eq!(prop_def[0].path, "/project/app/Entities/ProductImage.php");
        assert_eq!(prop_def[0].range.start.line, 6);
    }

    #[test]
    fn definition_jumps_for_relation_create_and_with_closure_select_columns() {
        let host = setup();
        host.add_file(
            "composer.json",
            r#"{"require":{"laravel/framework":"^11.0"},"autoload":{"psr-4":{"App\\":"app/"}}}"#,
        );
        host.add_file(
            "app/Entities/WorkOrder.php",
            r#"<?php
namespace App\Entities;

use Illuminate\Database\Eloquent\Model;

/**
 * @property int $id
 */
class WorkOrder extends Model
{
    public function details()
    {
        return $this->hasMany(WorkOrderDetail::class);
    }

    public function discounts()
    {
        return $this->hasMany(WorkOrderDiscount::class);
    }

    public function addServiceCost()
    {
        return $this->hasOne(WorkOrderAddServiceCost::class);
    }

    public function addReply(string $content)
    {
        return $this->details()->create([
            'content' => $content,
        ]);
    }
}
"#,
        );
        host.add_file(
            "app/Entities/WorkOrderDetail.php",
            r#"<?php
namespace App\Entities;

use Illuminate\Database\Eloquent\Model;

/**
 * @property string $content
 */
class WorkOrderDetail extends Model
{
    protected $fillable = ['content', 'create_username'];
    protected $casts = [
        'from' => 'integer',
        'is_last' => 'boolean',
    ];
}
"#,
        );
        host.add_file(
            "app/Entities/WorkOrderDiscount.php",
            r#"<?php
namespace App\Entities;

use Illuminate\Database\Eloquent\Model;

/**
 * @property int $id
 */
class WorkOrderDiscount extends Model
{
}
"#,
        );
        host.add_file(
            "app/Entities/WorkOrderAddServiceCost.php",
            r#"<?php
namespace App\Entities;

use Illuminate\Database\Eloquent\Model;

/**
 * @property int $yc_add_service_id
 * @property int $time_limit
 */
class WorkOrderAddServiceCost extends Model
{
}
"#,
        );

        let src = r#"<?php
namespace App\Http\Controllers;

use App\Entities\WorkOrder;

class WorkOrderController
{
    public function reply(WorkOrder $workOrder, string $content, int $id)
    {
        $workOrderDetail = $workOrder->details()->create([
            'content'         => $content,
            'create_username' => 'yuanxiaoman',
            'from'            => WorkOrderDetailFromEnums::FROM_YC,
            'is_last'         => CommonBoolEnums::YES,
        ]);

        $query = WorkOrder::query();
        $detail = WorkOrder::query()->with([
            'details' => function ($query) {
                $query->withTrashed();
            },
            'discounts' => function ($query) {
                $query->orderBy('id', 'desc');
            },
            'addServiceCost' => function ($query) {
                $query->select(['yc_add_service_id', 'time_limit']);
            },
        ])->find($id);

        $detail2 = WorkOrder::query()->with('addServiceCost', static fn ($q) => $q->select(['time_limit']))->find($id);
    }
}
"#;
        let mut plugin = Laravel::default();
        let d = doc("app/Http/Controllers/WorkOrderController.php", src);

        for (needle, expected_line) in [
            ("'content'", 6),
            ("'create_username'", 10),
            ("'from'", 12),
            ("'is_last'", 13),
        ] {
            let found = plugin.definition(&d, at(src, needle, 2));
            assert_eq!(found.len(), 1, "{needle}: {found:?}");
            assert_eq!(found[0].path, "/project/app/Entities/WorkOrderDetail.php");
            assert_eq!(found[0].range.start.line, expected_line, "{needle}");
        }

        let discount_id = plugin.definition(&d, at(src, "orderBy('id'", 10));
        assert_eq!(discount_id.len(), 1, "{discount_id:?}");
        assert_eq!(
            discount_id[0].path,
            "/project/app/Entities/WorkOrderDiscount.php"
        );
        assert_eq!(discount_id[0].range.start.line, 6);

        let svc_col = plugin.definition(&d, at(src, "'yc_add_service_id'", 3));
        assert_eq!(svc_col.len(), 1, "{svc_col:?}");
        assert_eq!(
            svc_col[0].path,
            "/project/app/Entities/WorkOrderAddServiceCost.php"
        );
        assert_eq!(svc_col[0].range.start.line, 6);

        let time_limit = plugin.definition(&d, at(src, "'time_limit'", 3));
        assert_eq!(time_limit.len(), 1, "{time_limit:?}");
        assert_eq!(
            time_limit[0].path,
            "/project/app/Entities/WorkOrderAddServiceCost.php"
        );
        assert_eq!(time_limit[0].range.start.line, 7);

        let rel_def = plugin.definition(&d, at(src, "'addServiceCost'", 3));
        assert_eq!(rel_def.len(), 1, "{rel_def:?}");
        assert_eq!(rel_def[0].path, "/project/app/Entities/WorkOrder.php");
        assert_eq!(rel_def[0].range.start.line, 20);

        let two_arg = plugin.definition(&d, at(src, "select(['time_limit'])", 10));
        assert_eq!(two_arg.len(), 1, "{two_arg:?}");
        assert_eq!(
            two_arg[0].path,
            "/project/app/Entities/WorkOrderAddServiceCost.php"
        );

        let model_src = host
            .invocation()
            .project()
            .unwrap()
            .read_file("app/Entities/WorkOrder.php")
            .unwrap();
        let md = doc("app/Entities/WorkOrder.php", &model_src);
        let self_rel = plugin.definition(&md, at(&model_src, "'content'", 2));
        assert_eq!(self_rel.len(), 1, "{self_rel:?}");
        assert_eq!(
            self_rel[0].path,
            "/project/app/Entities/WorkOrderDetail.php"
        );
        assert_eq!(self_rel[0].range.start.line, 6);
    }

    #[test]
    fn ternary_work_order_jumps_to_migration_or_ide_helper_models() {
        let host = setup();
        host.add_file(
            "composer.json",
            r#"{"require":{"laravel/framework":"^11.0"},"autoload":{"psr-4":{"App\\":"app/"}}}"#,
        );
        host.add_file(
            "app/Models/WorkOrder.php",
            r#"<?php
namespace App\Models;

use Illuminate\Database\Eloquent\Model;
use Illuminate\Database\Eloquent\Relations\HasMany;

class WorkOrder extends Model
{
    public function details(): HasMany
    {
        return $this->hasMany(WorkOrderDetail::class, 'work_order_id', 'id');
    }
}
"#,
        );
        host.add_file(
            "app/Models/WorkOrderDetail.php",
            r#"<?php
namespace App\Models;

use Illuminate\Database\Eloquent\Model;

class WorkOrderDetail extends Model
{
}
"#,
        );
        host.add_file(
            "_ide_helper_models.php",
            r#"<?php
namespace App\Models {
    /**
     * @property int $id
     * @property int $status
     */
    class WorkOrder extends \Eloquent {}

    /**
     * @property int $id
     * @property string $content
     * @property string $create_username
     * @property int $wms_visible
     */
    class WorkOrderDetail extends \Eloquent {}
}
"#,
        );

        let src = r#"<?php
namespace App\Http\Controllers;

use App\Models\WorkOrder;

class WorkOrderController
{
    public function reply($id, $content, $currentUser, $operator, $wmsVisible)
    {
        $workOrder = is_int($id) ? WorkOrder::query()->find($id) : $id;
        if ($workOrder->status != WorkOrderStatusEnums::PROCESSING) {
            throw new InvalidRequestException(__('状态不允许回复'));
        }
        $username = $currentUser->username ?? $operator ?? '仓库';
        $workOrderDetail = $workOrder->details()->create([
            'content'         => $content,
            'create_username' => $username,
            'from'            => WorkOrderDetailFromEnums::FROM_YC,
            'is_last'         => CommonBoolEnums::YES,
            'wms_visible'     => (int) $wmsVisible,
        ]);
    }
}
"#;
        let d = doc("app/Http/Controllers/WorkOrderController.php", src);
        let mut plugin = Laravel::default();

        // Without migration: falls back to _ide_helper_models.php
        let status_def = plugin.definition(&d, at(src, "->status", 3));
        assert_eq!(status_def.len(), 1, "{status_def:?}");
        assert_eq!(status_def[0].path, "/project/_ide_helper_models.php");
        assert_eq!(status_def[0].range.start.line, 4);

        for (needle, line) in [
            ("'content'", 10),
            ("'create_username'", 11),
            ("'wms_visible'", 12),
        ] {
            let found = plugin.definition(&d, at(src, needle, 2));
            assert_eq!(found.len(), 1, "{needle}: {found:?}");
            assert_eq!(found[0].path, "/project/_ide_helper_models.php");
            assert_eq!(found[0].range.start.line, line, "{needle}");
        }

        let members = plugin.completion(&d, at(src, "->status", 2), Some(">"));
        assert!(
            labels(&members).contains(&"status"),
            "{:?}",
            labels(&members)
        );

        // With both _ide_helper_models.php and migration: prefers _ide_helper_models.php,
        // falls back to migration for columns absent from _ide_helper_models.php.
        host.add_file(
            "database/migrations/2026_01_01_create_work_order_details.php",
            r#"<?php
use Illuminate\Database\Migrations\Migration;
use Illuminate\Database\Schema\Blueprint;
use Illuminate\Support\Facades\Schema;
return new class extends Migration {
    public function up(): void {
        Schema::create('work_order_details', function (Blueprint $table) {
            $table->id();
            $table->text('content');
            $table->tinyInteger('from');
            $table->boolean('wms_visible');
        });
    }
};
"#,
        );
        let mut plugin2 = Laravel::default();
        let found = plugin2.definition(&d, at(src, "'content'", 2));
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].path, "/project/_ide_helper_models.php");
        assert_eq!(found[0].range.start.line, 10);

        let from_def = plugin2.definition(&d, at(src, "'from'", 2));
        assert_eq!(from_def.len(), 1, "{from_def:?}");
        assert_eq!(
            from_def[0].path,
            "/project/database/migrations/2026_01_01_create_work_order_details.php"
        );
        assert_eq!(from_def[0].range.start.line, 9);
    }

    #[test]
    fn cross_method_and_property_chains_resolve_eloquent_columns() {
        let host = setup();
        host.add_file(
            "composer.json",
            r#"{"require":{"laravel/framework":"^11.0"},"autoload":{"psr-4":{"App\\":"app/"}}}"#,
        );
        host.add_file(
            "app/Models/WorkOrder.php",
            "<?php\nnamespace App\\Models;\nuse Illuminate\\Database\\Eloquent\\Model;\nuse Illuminate\\Database\\Eloquent\\Relations\\HasMany;\nclass WorkOrder extends Model\n{\n    public function details(): HasMany\n    {\n        return $this->hasMany(WorkOrderDetail::class);\n    }\n}\n",
        );
        host.add_file(
            "app/Models/WorkOrderDetail.php",
            "<?php\nnamespace App\\Models;\nuse Illuminate\\Database\\Eloquent\\Model;\n/**\n * @property string $content\n */\nclass WorkOrderDetail extends Model {}\n",
        );
        host.add_file(
            "app/Services/WorkOrderService.php",
            "<?php\nnamespace App\\Services;\nuse App\\Models\\WorkOrder;\nclass WorkOrderService\n{\n    public function find(int $id): ?WorkOrder { return WorkOrder::find($id); }\n    public static function fetch(int $id): WorkOrder { return WorkOrder::findOrFail($id); }\n}\n",
        );
        let src = r#"<?php
namespace App\Http\Controllers;

use App\Models\WorkOrder;
use App\Services\WorkOrderService;

class WorkOrderController
{
    public function __construct(
        private WorkOrderService $workOrderService,
        private WorkOrder $workOrder,
    ) {}

    public function handle(int $id, string $content, string $kind)
    {
        $this->workOrderService->find($id)->details()->create(['content' => $content]);
        $this->workOrder->details()->create(['content' => $content]);
        $fromStatic = WorkOrderService::fetch($id);
        $fromStatic->details()->create(['content' => $content]);
        $fromMatch = match ($kind) {
            'a' => WorkOrder::find($id),
            default => $this->workOrderService->find($id),
        };
        $fromMatch->details()->create(['content' => $content]);
        $fromTap = tap(WorkOrder::find($id), fn ($w) => $w);
        $fromTap->details()->create(['content' => $content]);
    }
}
"#;
        let d = doc("app/Http/Controllers/WorkOrderController.php", src);
        let mut plugin = Laravel::default();
        for needle in [
            "workOrderService->find($id)->details()->create(['content'",
            "workOrder->details()->create(['content'",
            "$fromStatic->details()->create(['content'",
            "$fromMatch->details()->create(['content'",
            "$fromTap->details()->create(['content'",
        ] {
            let off = src.find(needle).unwrap() + needle.len() - 3;
            let found = plugin.definition(&d, position(src, off));
            assert_eq!(found.len(), 1, "{needle}: {found:?}");
            assert_eq!(found[0].path, "/project/app/Models/WorkOrderDetail.php");
            assert_eq!(found[0].range.start.line, 4);
        }
    }

    #[test]
    fn db_table_columns_complete_and_jump_with_joins_and_aliases() {
        let host = setup();
        host.add_file(
            "composer.json",
            r#"{"require":{"laravel/framework":"^11.0"},"autoload":{"psr-4":{"App\\":"app/"}}}"#,
        );
        host.add_file(
            "app/Models/WorkOrder.php",
            "<?php\nnamespace App\\Models;\nuse Illuminate\\Database\\Eloquent\\Model;\n/**\n * @property int $id\n * @property int $status\n */\nclass WorkOrder extends Model {}\n",
        );
        host.add_file(
            "app/Models/WorkOrderDetail.php",
            "<?php\nnamespace App\\Models;\nuse Illuminate\\Database\\Eloquent\\Model;\n/**\n * @property int $id\n * @property string $content\n */\nclass WorkOrderDetail extends Model {}\n",
        );
        let src = r#"<?php
use Illuminate\Support\Facades\DB;

function query() {
    DB::table('work_order_details')->select(['content'])->where('content', 'x')->get();
    DB::table('work_orders as wo')
        ->leftJoin('work_order_details as d', 'd.work_order_id', '=', 'wo.id')
        ->select(['wo.status', 'd.content'])
        ->get();
    $q = DB::table('work_order_details');
    $q->where('content', 'y')->get();
}
"#;
        let d = doc("app/Http/Controllers/DbController.php", src);
        let mut plugin = Laravel::default();

        let direct = plugin.definition(&d, at(src, "select(['content'])", 10));
        assert_eq!(direct.len(), 1, "{direct:?}");
        assert_eq!(direct[0].path, "/project/app/Models/WorkOrderDetail.php");
        assert_eq!(direct[0].range.start.line, 5);

        let wo_status = plugin.definition(&d, at(src, "wo.status", 4));
        assert_eq!(wo_status.len(), 1, "{wo_status:?}");
        assert_eq!(wo_status[0].path, "/project/app/Models/WorkOrder.php");
        assert_eq!(wo_status[0].range.start.line, 5);

        let d_content = plugin.definition(&d, at(src, "d.content", 3));
        assert_eq!(d_content.len(), 1, "{d_content:?}");
        assert_eq!(d_content[0].path, "/project/app/Models/WorkOrderDetail.php");
        assert_eq!(d_content[0].range.start.line, 5);

        let split = plugin.definition(&d, at(src, "where('content', 'y')", 8));
        assert_eq!(split.len(), 1, "{split:?}");
        assert_eq!(split[0].path, "/project/app/Models/WorkOrderDetail.php");
        assert_eq!(split[0].range.start.line, 5);

        let complete_src = "<?php\nuse Illuminate\\Support\\Facades\\DB;\nDB::table('work_order_details')->where('');\n";
        let got = plugin.completion(
            &doc("app/Http/Controllers/DbController.php", complete_src),
            at(complete_src, "where('", 7),
            None,
        );
        assert!(labels(&got).contains(&"content"), "{:?}", labels(&got));
    }

    #[test]
    fn accessors_and_with_count_aggregates_complete_and_jump() {
        let host = setup();
        host.add_file(
            "composer.json",
            r#"{"require":{"laravel/framework":"^11.0"},"autoload":{"psr-4":{"App\\":"app/"}}}"#,
        );
        host.add_file(
            "app/Models/WorkOrder.php",
            r#"<?php
namespace App\Models;

use Illuminate\Database\Eloquent\Casts\Attribute;
use Illuminate\Database\Eloquent\Model;
use Illuminate\Database\Eloquent\Relations\HasMany;

class WorkOrder extends Model
{
    public function details(): HasMany
    {
        return $this->hasMany(WorkOrderDetail::class);
    }

    public function getStatusTextAttribute(): string
    {
        return '';
    }

    protected function fullTitle(): Attribute
    {
        return Attribute::make(get: fn () => '');
    }
}
"#,
        );
        host.add_file(
            "app/Models/WorkOrderDetail.php",
            "<?php\nnamespace App\\Models;\nuse Illuminate\\Database\\Eloquent\\Model;\nclass WorkOrderDetail extends Model {}\n",
        );
        let src = r#"<?php
use App\Models\WorkOrder;

function show(int $id) {
    $workOrder = WorkOrder::query()->withCount('details')->find($id);
    echo $workOrder->status_text;
    echo $workOrder->full_title;
    echo $workOrder->details_count;
    echo $workOrder->
}
"#;
        let d = doc("app/Http/Controllers/WoController.php", src);
        let mut plugin = Laravel::default();

        let status_text = plugin.definition(&d, at(src, "->status_text", 4));
        assert_eq!(status_text.len(), 1, "{status_text:?}");
        assert_eq!(status_text[0].path, "/project/app/Models/WorkOrder.php");
        assert_eq!(status_text[0].range.start.line, 14);

        let full_title = plugin.definition(&d, at(src, "->full_title", 4));
        assert_eq!(full_title.len(), 1, "{full_title:?}");
        assert_eq!(full_title[0].path, "/project/app/Models/WorkOrder.php");
        assert_eq!(full_title[0].range.start.line, 19);

        let count_def = plugin.definition(&d, at(src, "->details_count", 4));
        assert_eq!(count_def.len(), 1, "{count_def:?}");
        assert_eq!(count_def[0].path, "/project/app/Models/WorkOrder.php");
        assert_eq!(count_def[0].range.start.line, 9);

        let got = plugin.completion(&d, at(src, "$workOrder->\n", 12), Some(">"));
        let names = labels(&got);
        assert!(names.contains(&"status_text"), "{names:?}");
        assert!(names.contains(&"full_title"), "{names:?}");
        assert!(names.contains(&"details_count"), "{names:?}");
    }

    #[test]
    fn unknown_column_inspection_uses_ide_helper_models_without_migrations() {
        let host = setup();
        host.add_file(
            "composer.json",
            r#"{"require":{"laravel/framework":"^11.0"},"autoload":{"psr-4":{"App\\":"app/"}}}"#,
        );
        host.add_file(
            "app/Models/Invoice.php",
            "<?php\nnamespace App\\Models;\nuse Illuminate\\Database\\Eloquent\\Model;\nclass Invoice extends Model {}\n",
        );
        host.add_file(
            "_ide_helper_models.php",
            "<?php\nnamespace App\\Models {\n    /**\n     * @property int $id\n     * @property string $invoice_number\n     * @property int $total_cents\n     */\n    class Invoice extends \\Eloquent {}\n}\n",
        );
        let src = "<?php\nuse App\\Models\\Invoice;\nInvoice::query()->where('invoice_number', 'A-1')->where('invoce_number', 'bad')->get();\n";
        let mut plugin = Laravel::default();
        let found = plugin.findings(
            &host.invocation().project().unwrap(),
            "/project",
            "/project/app/X.php",
            src,
        );
        let col_findings: Vec<_> = found
            .iter()
            .filter(|f| f.code == "laravel.unknown-column")
            .collect();
        assert_eq!(col_findings.len(), 1, "{col_findings:?}");
        assert!(
            col_findings[0].message.contains("invoce_number"),
            "{col_findings:?}"
        );
        assert!(
            col_findings[0].message.contains("invoice_number"),
            "{col_findings:?}"
        );
    }

    #[test]
    fn discovers_nwidart_v11_models_and_resolves_form_request_properties() {
        let host = setup();
        host.add_file(
            "composer.json",
            r#"{"require":{"laravel/framework":"^11.0","nwidart/laravel-modules":"^11.0"},"autoload":{"psr-4":{"App\\":"app/"}}}"#,
        );
        host.add_file("modules_statuses.json", r#"{"WorkOrder": true}"#);
        host.add_file(
            "Modules/WorkOrder/app/Models/OrderItem.php",
            "<?php\nnamespace Modules\\WorkOrder\\Models;\nuse Illuminate\\Database\\Eloquent\\Model;\n/**\n * @property int $qty\n */\nclass OrderItem extends Model {}\n",
        );
        host.add_file(
            "app/Model/LegacyOrder.php",
            "<?php\nnamespace App\\Model;\nuse Illuminate\\Database\\Eloquent\\Model;\n/**\n * @property string $order_no\n */\nclass LegacyOrder extends Model {}\n",
        );
        host.add_file(
            "app/Http/Requests/StoreWorkOrderRequest.php",
            r#"<?php
namespace App\Http\Requests;

use Illuminate\Foundation\Http\FormRequest;

class StoreWorkOrderRequest extends FormRequest
{
    public function rules(): array
    {
        return [
            'order_id' => ['required', 'integer'],
            'remark' => 'nullable|string',
        ];
    }
}
"#,
        );
        let src = r#"<?php
namespace App\Http\Controllers;

use App\Http\Requests\StoreWorkOrderRequest;
use App\Model\LegacyOrder;
use Modules\WorkOrder\Models\OrderItem;

class OrderController
{
    public function store(StoreWorkOrderRequest $request)
    {
        $id = $request->order_id;
        $request->
        OrderItem::query()->where('qty', 1)->get();
        LegacyOrder::query()->where('order_no', 'L1')->get();
    }
}
"#;
        let d = doc("app/Http/Controllers/OrderController.php", src);
        let mut plugin = Laravel::default();

        let req_def = plugin.definition(&d, at(src, "->order_id", 4));
        assert_eq!(req_def.len(), 1, "{req_def:?}");
        assert_eq!(
            req_def[0].path,
            "/project/app/Http/Requests/StoreWorkOrderRequest.php"
        );
        assert_eq!(req_def[0].range.start.line, 10);

        let req_items = plugin.completion(&d, at(src, "$request->\n", 10), Some(">"));
        let req_names = labels(&req_items);
        assert!(req_names.contains(&"order_id"), "{req_names:?}");
        assert!(req_names.contains(&"remark"), "{req_names:?}");

        let item_def = plugin.definition(&d, at(src, "'qty'", 2));
        assert_eq!(item_def.len(), 1, "{item_def:?}");
        assert_eq!(
            item_def[0].path,
            "/project/Modules/WorkOrder/app/Models/OrderItem.php"
        );
        assert_eq!(item_def[0].range.start.line, 4);

        let legacy_def = plugin.definition(&d, at(src, "'order_no'", 2));
        assert_eq!(legacy_def.len(), 1, "{legacy_def:?}");
        assert_eq!(legacy_def[0].path, "/project/app/Model/LegacyOrder.php");
        assert_eq!(legacy_def[0].range.start.line, 4);
    }

    #[test]
    fn activate_stays_fast_without_syncing_helpers_or_facts() {
        let host = setup().with_capabilities(&["project.read", "editor.read", "process:php"]);
        let runs = std::rc::Rc::new(std::cell::RefCell::new(0usize));
        let counter = runs.clone();
        host.on_process("php", move |_args, _stdin| {
            *counter.borrow_mut() += 1;
            Ok(openidea_plugin::ProcessOutput {
                status: Some(0),
                stdout: String::new(),
                stderr: String::new(),
            })
        });
        let mut plugin = Laravel::default();
        plugin
            .activate(&host.context("pedro.laravel-openidea"))
            .unwrap();
        assert_eq!(host.status_items()[STATUS_ID].text, "Laravel 12.3.0");
        assert!(!plugin.facts_ready("/project"));
        assert!(!plugin.helpers_synced.contains_key("/project"));
        assert_eq!(*runs.borrow(), 0, "activate must not spawn php");
    }

    #[test]
    fn sync_helpers_caches_up_to_date_stub_across_focus_events() {
        let host = setup().with_capabilities(&["project.read", "editor.read", "process:php"]);
        let model = helpers::user_model(&std::fs::read_to_string("/dev/null").unwrap_or_default());
        let wanted = helpers::stub_for(&model, &[]);
        host.add_file(helpers::STUB_PATH, &wanted);
        host.add_file(hubtabs::INDEX, &hubtabs::wanted());
        let runs = std::rc::Rc::new(std::cell::RefCell::new(0usize));
        let counter = runs.clone();
        host.on_process("php", move |_args, _stdin| {
            *counter.borrow_mut() += 1;
            Ok(openidea_plugin::ProcessOutput {
                status: Some(0),
                stdout: String::new(),
                stderr: String::new(),
            })
        });
        let mut plugin = Laravel::default();
        let file = "/project/app/Http/Controllers/UsersController.php";
        plugin.handle_events(
            &[Event::EditorFocused(Some(file.into()))],
            &host.invocation(),
        );
        assert_eq!(plugin.helpers_synced.get("/project"), Some(&true));
        plugin.handle_events(
            &[Event::EditorFocused(Some(file.into()))],
            &host.invocation(),
        );
        assert_eq!(plugin.helpers_synced.get("/project"), Some(&true));
        assert_eq!(*runs.borrow(), 0, "up-to-date stub must not spawn php");
    }

    #[test]
    fn saving_non_model_file_preserves_facts_cache_while_ide_helper_invalidates_it() {
        let host = setup();
        host.add_file(
            "_ide_helper_models.php",
            "<?php\nnamespace App\\Models {\n    /**\n     * @property string $old_col\n     */\n    class User {}\n}\n",
        );
        let mut plugin = Laravel::default();
        let project = project::project_of("/project/app/Models/User.php").unwrap();
        let before_facts = plugin.cached_facts(&project, "/project");
        assert!(plugin.facts_ready("/project"));
        assert!(before_facts.1["users"].contains("old_col"));
        assert!(
            plugin
                .ide_helper_index(&project, "/project")
                .get("App\\Models\\User", "User")
                .iter()
                .any(|p| p.name == "old_col")
        );

        plugin.handle_events(
            &[Event::FileSaved(
                "/project/app/Http/Controllers/UsersController.php".into(),
            )],
            &host.invocation(),
        );
        assert!(
            plugin.facts_ready("/project"),
            "saving a controller must keep facts_cache warm"
        );
        assert!(
            std::rc::Rc::ptr_eq(&before_facts, &plugin.cached_facts(&project, "/project")),
            "saving a controller must not rebuild facts_cache"
        );

        host.add_file(
            "_ide_helper_models.php",
            "<?php\nnamespace App\\Models {\n    /**\n     * @property string $new_col\n     */\n    class User {}\n}\n",
        );
        plugin.handle_events(
            &[Event::FileSaved("/project/_ide_helper_models.php".into())],
            &host.invocation(),
        );
        let after_facts = plugin.cached_facts(&project, "/project");
        assert!(
            !std::rc::Rc::ptr_eq(&before_facts, &after_facts),
            "saving _ide_helper_models.php must invalidate facts_cache"
        );
        assert!(after_facts.1["users"].contains("new_col"));
        assert!(!after_facts.1["users"].contains("old_col"));
        let props = plugin.ide_helper_index(&project, "/project");
        let names: Vec<&str> = props
            .get("App\\Models\\User", "User")
            .iter()
            .map(|p| p.name.as_str())
            .collect();
        assert_eq!(names, ["new_col"]);
    }

    #[test]
    fn findings_cache_reuses_results_on_cursor_moves_and_invalidates_on_edits() {
        let host = setup();
        let mut plugin = Laravel::default();
        let project = project::project_of("/project/app/Http/Controllers/A.php").unwrap();
        let path = "/project/app/Http/Controllers/A.php";
        let text = "<?php\nUser::where('emial', 'x')->get();\n";

        let first = plugin.cached_findings(&project, "/project", path, text);
        let second = plugin.cached_findings(&project, "/project", path, text);
        assert!(
            std::rc::Rc::ptr_eq(&first, &second),
            "repeated calls with identical text must reuse cached findings"
        );
        assert_eq!(first.len(), 1);

        let edited = "<?php\nUser::where('email', 'x')->get();\n";
        let after_edit = plugin.cached_findings(&project, "/project", path, edited);
        assert!(!std::rc::Rc::ptr_eq(&first, &after_edit));
        assert!(after_edit.is_empty());

        host.set_setting("unknownColumnInspection", "false");
        let after_toggle = plugin.cached_findings(&project, "/project", path, text);
        assert!(!std::rc::Rc::ptr_eq(&first, &after_toggle));
        assert!(after_toggle.is_empty());
        host.set_setting("unknownColumnInspection", "true");

        let refreshed = plugin.cached_findings(&project, "/project", path, text);
        plugin.handle_events(
            &[Event::FileSaved("/project/app/Models/User.php".into())],
            &host.invocation(),
        );
        let after_model_save = plugin.cached_findings(&project, "/project", path, text);
        assert!(
            !std::rc::Rc::ptr_eq(&refreshed, &after_model_save),
            "saving a model must invalidate findings_cache"
        );
    }

    #[test]
    fn inlay_hints_skips_unrelated_indexes_when_viewport_has_no_usages() {
        let _host = setup();
        let mut plugin = Laravel::default();
        let text = "<?php\nnamespace App\\Services;\n\nclass PlainService\n{\n    public function add(int $a, int $b): int\n    {\n        return $a + $b;\n    }\n}\n";
        let d = doc("app/Services/PlainService.php", text);
        let visible = Range::new(Position::new(0, 0), Position::new(20, 0));
        assert!(plugin.inlay_hints(&d, visible).is_empty());
        assert!(plugin.cache.built_len("/project", RefKind::Route).is_none());
        assert!(
            plugin
                .cache
                .built_len("/project", RefKind::Config)
                .is_none()
        );
        assert!(
            plugin
                .cache
                .built_len("/project", RefKind::Translation)
                .is_none()
        );
    }

    #[test]
    fn hover_code_actions_and_file_actions_do_not_load_framework_on_plain_code() {
        use openidea_plugin::file_actions::FileActions;
        let _host = setup();
        let mut plugin = Laravel::default();
        let text = "<?php\nnamespace App\\Http\\Controllers;\n\nclass PlainController\n{\n    public function ping(): int\n    {\n        return 1;\n    }\n}\n";
        let d = doc("app/Http/Controllers/PlainController.php", text);
        let pos = at(text, "ping", 1);
        assert!(plugin.hover(&d, pos).is_none());
        assert!(plugin.code_actions(&d, Range::new(pos, pos)).is_empty());
        assert!(plugin.file_actions(&d, Range::new(pos, pos)).is_empty());
        let _ = plugin.line_markers(&d);
        assert!(!plugin.cache.has_framework("/project"));
        assert!(!plugin.store("/project").ready());
    }

    #[test]
    fn database_index_all_populates_tables_and_columns_together() {
        let _host = setup();
        let mut plugin = Laravel::default();
        let project = project::project_of("/project/app/Models/User.php").unwrap();
        let tables = plugin.cache.get(RefKind::Table, &project, "/project");
        assert!(!tables.is_empty());
        assert!(
            plugin
                .cache
                .built_len("/project", RefKind::Column)
                .is_some()
        );
    }

    #[test]
    fn model_index_caches_model_sources_for_check_facts() {
        let _host = setup();
        let mut plugin = Laravel::default();
        let project = project::project_of("/project/app/Models/User.php").unwrap();
        let models = plugin.cache.get(RefKind::Model, &project, "/project");
        assert!(!models.is_empty());
        assert!(
            plugin
                .cache
                .model_source("/project", "/project/app/Models/User.php")
                .is_some()
        );
    }

    #[test]
    fn module_config_keys_jump_both_ways_and_emit_find_usages_edges() {
        let host = setup();
        host.add_file(
            "composer.json",
            r#"{"require":{"laravel/framework":"^11.0","nwidart/laravel-modules":"^11.0"}}"#,
        );
        host.add_file(
            "modules_statuses.json",
            r#"{"WorkOrder":true,"Billing":true}"#,
        );
        let wo_config = "<?php\nreturn [\n    'timeout' => 30,\n];\n";
        let wo_express = "<?php\nreturn [\n    'url' => 'https://express.example.test',\n];\n";
        let billing_invoice = "<?php\nreturn [\n    'prefix' => 'INV',\n];\n";
        host.add_file("Modules/WorkOrder/Config/config.php", wo_config);
        host.add_file("Modules/WorkOrder/Config/express.php", wo_express);
        host.add_file(
            "Modules/WorkOrder/Providers/WorkOrderServiceProvider.php",
            "<?php\nclass WorkOrderServiceProvider {\n    public function register() {\n        $this->mergeConfigFrom(module_path($this->moduleName, 'Config/express.php'), 'yc_express');\n    }\n}\n",
        );
        host.add_file("Modules/Billing/config/invoice.php", billing_invoice);
        let wo_service = "<?php\nclass WorkOrderService {\n    public function run() {\n        return config('workorder.timeout') . config('yc_express.url');\n    }\n}\n";
        host.add_file(
            "Modules/WorkOrder/Services/WorkOrderService.php",
            wo_service,
        );
        let app_service = "<?php\nclass InvoiceService {\n    public function prefix() {\n        return config('billing.invoice.prefix');\n    }\n}\n";
        host.add_file("app/Services/InvoiceService.php", app_service);

        let mut plugin = Laravel::default();
        let pairs = |locs: Vec<Location>| -> Vec<(String, u32)> {
            let mut out: Vec<_> = locs
                .into_iter()
                .map(|l| {
                    (
                        l.path.trim_start_matches("/project/").to_owned(),
                        l.range.start.line,
                    )
                })
                .collect();
            out.sort();
            out
        };

        // Forward jumps from usages to module Config files.
        let wo_doc = doc(
            "Modules/WorkOrder/Services/WorkOrderService.php",
            wo_service,
        );
        assert_eq!(
            pairs(plugin.definition(&wo_doc, at(wo_service, "workorder.timeout", 3))),
            [("Modules/WorkOrder/Config/config.php".to_owned(), 2)]
        );
        assert_eq!(
            pairs(plugin.definition(&wo_doc, at(wo_service, "yc_express.url", 3))),
            [("Modules/WorkOrder/Config/express.php".to_owned(), 2)]
        );
        let inv_doc = doc("app/Services/InvoiceService.php", app_service);
        assert_eq!(
            pairs(plugin.definition(&inv_doc, at(app_service, "billing.invoice.prefix", 3))),
            [("Modules/Billing/config/invoice.php".to_owned(), 2)]
        );

        // Reverse jumps on a fresh cold plugin instance.
        let mut cold = Laravel::default();
        let wo_cfg_doc = doc("Modules/WorkOrder/Config/config.php", wo_config);
        assert_eq!(
            pairs(cold.definition(&wo_cfg_doc, at(wo_config, "timeout", 2))),
            [(
                "Modules/WorkOrder/Services/WorkOrderService.php".to_owned(),
                3
            )]
        );
        let wo_exp_doc = doc("Modules/WorkOrder/Config/express.php", wo_express);
        assert_eq!(
            pairs(cold.definition(&wo_exp_doc, at(wo_express, "url", 1))),
            [(
                "Modules/WorkOrder/Services/WorkOrderService.php".to_owned(),
                3
            )]
        );
        let bill_doc = doc("Modules/Billing/config/invoice.php", billing_invoice);
        assert_eq!(
            pairs(cold.definition(&bill_doc, at(billing_invoice, "prefix", 2))),
            [("app/Services/InvoiceService.php".to_owned(), 3)]
        );

        // DocumentIndexer emits matching definition & reference edges for Find Usages.
        let cfg_edges = plugin.key_edges("/project/Modules/WorkOrder/Config/config.php", wo_config);
        assert!(
            cfg_edges
                .definitions
                .iter()
                .any(|a| a.key == "laravel-config#workorder.timeout"),
            "{:?}",
            cfg_edges.definitions
        );
        let exp_edges =
            plugin.key_edges("/project/Modules/WorkOrder/Config/express.php", wo_express);
        assert!(
            exp_edges
                .definitions
                .iter()
                .any(|a| a.key == "laravel-config#yc_express.url"),
            "{:?}",
            exp_edges.definitions
        );
        let ref_edges = plugin.key_edges(
            "/project/Modules/WorkOrder/Services/WorkOrderService.php",
            wo_service,
        );
        assert!(
            ref_edges
                .references
                .iter()
                .any(|a| a.key == "laravel-config#workorder.timeout"),
            "{:?}",
            ref_edges.references
        );
        assert!(
            ref_edges
                .references
                .iter()
                .any(|a| a.key == "laravel-config#yc_express.url"),
            "{:?}",
            ref_edges.references
        );
    }
}
