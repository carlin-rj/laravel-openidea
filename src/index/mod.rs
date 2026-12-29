mod assets;
mod auth;
mod blade;
mod classes;
mod config;
pub mod database;
mod env;
pub mod folio;
mod lang;
mod middleware;
mod models;
pub mod openapi;
mod packages;
pub mod routes;
pub mod rules;
mod views;

use crate::project::rel;
use openidea_plugin::providers::CompletionKind;
use openidea_plugin::{Location, Project, Range};
use std::collections::BTreeMap;
use std::rc::Rc;
use std::time::Instant;

use crate::framework::Framework;
pub use classes::{Class, parse_class};

const SLOW_INDEX_MS: u128 = 2000;
pub use models::{is_model, plural, relation_of, relation_of_raw, table_for};
pub use routes::{parse as parse_routes, parse_with_root as parse_routes_with_root};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum RefKind {
    Config,
    Route,
    RouteAction,
    View,
    Env,
    Translation,
    Disk,
    CacheStore,
    Queue,
    LogChannel,
    DbConnection,
    Mailer,
    Guard,
    PasswordBroker,
    Broadcaster,
    Middleware,
    Ability,
    RateLimiter,
    Table,
    Column,
    Model,
    Relation,
    Scope,
    Controller,
    Component,
    Livewire,
    InertiaPage,
    Section,
    Stack,
    Asset,
    Rule,
    OpenApi,
    TokenAbility,
    Channel,
    Command,
    QueueName,
    Role,
    Permission,
    SocialiteDriver,
    Directive,
    Pivot,
}

impl RefKind {
    pub const ALL: [RefKind; 41] = [
        Self::Config,
        Self::Route,
        Self::RouteAction,
        Self::View,
        Self::Env,
        Self::Translation,
        Self::Disk,
        Self::CacheStore,
        Self::Queue,
        Self::LogChannel,
        Self::DbConnection,
        Self::Mailer,
        Self::Guard,
        Self::PasswordBroker,
        Self::Broadcaster,
        Self::Middleware,
        Self::Ability,
        Self::RateLimiter,
        Self::Table,
        Self::Column,
        Self::Model,
        Self::Relation,
        Self::Scope,
        Self::Controller,
        Self::Component,
        Self::Livewire,
        Self::InertiaPage,
        Self::Section,
        Self::Stack,
        Self::Asset,
        Self::Rule,
        Self::OpenApi,
        Self::TokenAbility,
        Self::Channel,
        Self::Command,
        Self::QueueName,
        Self::Role,
        Self::Permission,
        Self::SocialiteDriver,
        Self::Directive,
        Self::Pivot,
    ];

    pub fn completion_kind(self) -> CompletionKind {
        match self {
            Self::Config => CompletionKind::Property,
            Self::Route | Self::RouteAction => CompletionKind::Reference,
            Self::View | Self::InertiaPage | Self::Asset => CompletionKind::File,
            Self::Env => CompletionKind::Constant,
            Self::Translation => CompletionKind::Text,
            Self::Disk
            | Self::CacheStore
            | Self::Queue
            | Self::LogChannel
            | Self::DbConnection
            | Self::Mailer
            | Self::Guard
            | Self::PasswordBroker
            | Self::Broadcaster => CompletionKind::Value,
            Self::Middleware | Self::RateLimiter => CompletionKind::Interface,
            Self::Ability => CompletionKind::Event,
            Self::Table => CompletionKind::Struct,
            Self::Column => CompletionKind::Field,
            Self::Model | Self::Component | Self::Livewire => CompletionKind::Class,
            Self::Relation | Self::Scope | Self::Controller => CompletionKind::Reference,
            Self::Section | Self::Stack => CompletionKind::Module,
            Self::Rule => CompletionKind::Keyword,
            Self::OpenApi => CompletionKind::Reference,
            Self::TokenAbility | Self::Role | Self::Permission => CompletionKind::Event,
            Self::Channel | Self::QueueName | Self::SocialiteDriver => CompletionKind::Value,
            Self::Command => CompletionKind::Value,
            Self::Directive => CompletionKind::Keyword,
            Self::Pivot => CompletionKind::Field,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Config => "config keys",
            Self::Route => "routes",
            Self::RouteAction => "route actions",
            Self::View => "views",
            Self::Env => "env variables",
            Self::Translation => "translations",
            Self::Disk => "disks",
            Self::CacheStore => "cache stores",
            Self::Queue => "queue connections",
            Self::LogChannel => "log channels",
            Self::DbConnection => "database connections",
            Self::Mailer => "mailers",
            Self::Guard => "guards",
            Self::PasswordBroker => "password brokers",
            Self::Broadcaster => "broadcasters",
            Self::Middleware => "middleware",
            Self::Ability => "abilities",
            Self::RateLimiter => "rate limiters",
            Self::Table => "tables",
            Self::Column => "columns",
            Self::Model => "models",
            Self::Relation => "relations",
            Self::Scope => "scopes",
            Self::Controller => "controller methods",
            Self::Component => "Blade components",
            Self::Livewire => "Livewire components",
            Self::InertiaPage => "Inertia pages",
            Self::Section => "sections",
            Self::Stack => "stacks",
            Self::Asset => "assets",
            Self::Rule => "validation rules",
            Self::OpenApi => "OpenAPI components",
            Self::TokenAbility => "token abilities",
            Self::Channel => "broadcast channels",
            Self::Command => "Artisan commands",
            Self::QueueName => "queues",
            Self::Role => "roles",
            Self::Permission => "permissions",
            Self::SocialiteDriver => "Socialite drivers",
            Self::Directive => "Blade directives",
            Self::Pivot => "pivot attributes",
        }
    }

    fn config_prefix(self) -> Option<&'static str> {
        Some(match self {
            Self::Disk => "filesystems.disks",
            Self::CacheStore => "cache.stores",
            Self::Queue => "queue.connections",
            Self::LogChannel => "logging.channels",
            Self::DbConnection => "database.connections",
            Self::Mailer => "mail.mailers",
            Self::Guard => "auth.guards",
            Self::PasswordBroker => "auth.passwords",
            Self::Broadcaster => "broadcasting.connections",
            _ => return None,
        })
    }

    pub fn affected_by(rel_path: &str) -> Vec<RefKind> {
        let p = rel_path.replace('\\', "/");
        let has = |prefixes: &[&str]| prefixes.iter().any(|x| p.starts_with(x));
        let module = crate::modules::is_module_path(&p);
        let statuses = p == "modules_statuses.json";
        Self::ALL
            .into_iter()
            .filter(|kind| match kind {
                Self::Config => {
                    has(&["config/"])
                        || statuses
                        || (module
                            && (p.contains("/Config/")
                                || p.contains("/config/")
                                || p.ends_with("/module.json")
                                || p.ends_with("ServiceProvider.php")))
                }
                k if k.config_prefix().is_some() => {
                    has(&["config/"])
                        || statuses
                        || (module
                            && (p.contains("/Config/")
                                || p.contains("/config/")
                                || p.ends_with("/module.json")
                                || p.ends_with("ServiceProvider.php")))
                }
                Self::Route | Self::RouteAction => {
                    has(&[
                        "routes/",
                        "bootstrap/app.php",
                        "bootstrap/cache/",
                        "app/Providers/",
                        "resources/views/",
                    ]) || statuses
                        || (module && (p.contains("/Routes/") || p.contains("/Providers/")))
                }
                Self::View | Self::Section | Self::Stack => {
                    has(&["resources/views/"])
                        || statuses
                        || (module && p.contains("/Resources/views/"))
                }
                Self::Env => has(&[".env"]),
                Self::Translation => {
                    has(&["lang/", "resources/lang/"])
                        || statuses
                        || (module && p.contains("/Resources/lang/"))
                }
                Self::Middleware => has(&[
                    "bootstrap/app.php",
                    "app/Http/Kernel.php",
                    "composer.lock",
                    "vendor/composer/installed.json",
                ]),
                Self::Rule => is_framework_manifest(&p),
                Self::Ability | Self::RateLimiter => {
                    has(&["app/"])
                        || statuses
                        || (module && (p.contains("/Providers/") || p.contains("/Policies/")))
                }
                Self::Table | Self::Column => {
                    has(&["database/migrations/", "app/Models/"])
                        || statuses
                        || (module
                            && (p.contains("/Database/Migrations/")
                                || p.contains("/Database/migrations/")
                                || p.contains("/Models/")
                                || p.contains("/Entities/")))
                }
                Self::Model | Self::Relation | Self::Scope | Self::Pivot => {
                    (p.starts_with("app/") && p.contains("/Models/"))
                        || statuses
                        || (module && (p.contains("/Models/") || p.contains("/Entities/")))
                }
                Self::Controller => {
                    has(&["app/"]) || statuses || (module && p.contains("/Http/Controllers/"))
                }
                Self::Component => has(&["resources/views/components/", "app/View/Components/"]),
                Self::Livewire => has(&[
                    "app/Livewire/",
                    "app/Http/Livewire/",
                    "resources/views/livewire/",
                ]),
                Self::InertiaPage => has(&["resources/js/"]),
                Self::Asset => has(&["resources/", "public/", "vite.config"]),
                Self::OpenApi | Self::TokenAbility | Self::QueueName => {
                    has(&["app/", "docs/", "routes/", "config/"])
                }
                Self::Channel => has(&["routes/"]),
                Self::Command => {
                    has(&["app/", "routes/console.php"])
                        || statuses
                        || (module && p.contains("/Console/"))
                }
                Self::Role | Self::Permission => has(&["database/", "app/"]),
                Self::SocialiteDriver => has(&["config/"]),
                Self::Directive => has(&["app/"]),
                _ => false,
            })
            .collect()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub key: String,
    pub detail: Option<String>,
    pub location: Location,
}

impl Entry {
    pub fn new(key: impl Into<String>, detail: Option<String>, path: &str, range: Range) -> Self {
        Self {
            key: key.into(),
            detail,
            location: Location {
                path: path.to_owned(),
                range,
            },
        }
    }
}

#[derive(Default)]
pub struct Cache {
    built: BTreeMap<(String, RefKind), Rc<Vec<Entry>>>,
    frameworks: BTreeMap<String, Rc<Framework>>,
    model_sources: BTreeMap<String, Rc<BTreeMap<String, String>>>,
    pub locale: String,
}

impl Cache {
    pub fn model_sources(&self, root: &str) -> Option<Rc<BTreeMap<String, String>>> {
        self.model_sources.get(root).cloned()
    }

    pub fn model_source(&self, root: &str, path: &str) -> Option<String> {
        self.model_sources.get(root)?.get(path).cloned()
    }

    pub fn framework(&self, root: &str) -> Rc<Framework> {
        self.frameworks.get(root).cloned().unwrap_or_default()
    }

    pub fn has_framework(&self, root: &str) -> bool {
        self.frameworks.contains_key(root)
    }

    pub fn load_framework(&mut self, project: &Project, root: &str) {
        if self.has_framework(root) {
            return;
        }
        let started = Instant::now();
        let read = |path: &str| project.read_file(path).ok();
        let mut framework = crate::framework::load(&read, root);
        let classes = crate::hierarchy::BASES
            .iter()
            .chain(crate::hierarchy::INTERFACES)
            .chain(crate::hierarchy::TRAITS)
            .map(|known| known.fqn)
            .chain(crate::refs::CAST_TYPES.iter().map(|(name, _)| *name))
            .filter(|fqn| fqn.starts_with("Illuminate\\"));
        let packages = crate::directives::PACKAGES
            .iter()
            .flat_map(|(names, _)| names.iter().copied());
        let exists = |path: &str| project.exists(path).unwrap_or(false);
        framework.check(&exists, classes, packages);
        let took = started.elapsed().as_millis();
        if took > SLOW_INDEX_MS {
            crate::audit::warn(
                "index",
                format!("reading vendor/laravel/framework took {took} ms"),
            );
        }
        self.frameworks.insert(root.to_owned(), Rc::new(framework));
        for kind in [RefKind::Rule, RefKind::Middleware] {
            self.built.remove(&(root.to_owned(), kind));
        }
    }

    pub fn get(&mut self, kind: RefKind, project: &Project, root: &str) -> Rc<Vec<Entry>> {
        let key = (root.to_owned(), kind);
        if let Some(entries) = self.built.get(&key) {
            return entries.clone();
        }
        if matches!(kind, RefKind::Route | RefKind::RouteAction) {
            let started = Instant::now();
            let (named, actions) = routes::index_all(project, root);
            let took = started.elapsed().as_millis();
            if took > SLOW_INDEX_MS {
                crate::audit::warn(
                    "index",
                    format!("indexing routes took {took} ms ({} entries)", named.len()),
                );
            }
            let named = Rc::new(named);
            let actions = Rc::new(actions);
            self.built
                .insert((root.to_owned(), RefKind::Route), named.clone());
            self.built
                .insert((root.to_owned(), RefKind::RouteAction), actions.clone());
            return match kind {
                RefKind::Route => named,
                _ => actions,
            };
        }
        if matches!(kind, RefKind::Table | RefKind::Column) {
            let started = Instant::now();
            let (tables, columns) = database::index_all(project, root);
            let took = started.elapsed().as_millis();
            if took > SLOW_INDEX_MS {
                crate::audit::warn(
                    "index",
                    format!(
                        "indexing database schema took {took} ms ({} tables, {} columns)",
                        tables.len(),
                        columns.len()
                    ),
                );
            }
            let tables = Rc::new(tables);
            let columns = Rc::new(columns);
            self.built
                .insert((root.to_owned(), RefKind::Table), tables.clone());
            self.built
                .insert((root.to_owned(), RefKind::Column), columns.clone());
            return match kind {
                RefKind::Table => tables,
                _ => columns,
            };
        }
        if matches!(
            kind,
            RefKind::Model | RefKind::Relation | RefKind::Scope | RefKind::Pivot
        ) {
            let started = Instant::now();
            let (m, r, s, p, sources) = models::index_all(project, root);
            let took = started.elapsed().as_millis();
            if took > SLOW_INDEX_MS {
                crate::audit::warn(
                    "index",
                    format!("indexing models took {took} ms ({} entries)", m.len()),
                );
            }
            let m = Rc::new(m);
            let r = Rc::new(r);
            let s = Rc::new(s);
            let p = Rc::new(p);
            self.model_sources.insert(root.to_owned(), Rc::new(sources));
            self.built
                .insert((root.to_owned(), RefKind::Model), m.clone());
            self.built
                .insert((root.to_owned(), RefKind::Relation), r.clone());
            self.built
                .insert((root.to_owned(), RefKind::Scope), s.clone());
            self.built
                .insert((root.to_owned(), RefKind::Pivot), p.clone());
            return match kind {
                RefKind::Model => m,
                RefKind::Relation => r,
                RefKind::Scope => s,
                _ => p,
            };
        }
        let started = Instant::now();
        let entries = Rc::new(match kind.config_prefix() {
            Some(prefix) => {
                let mut entries = derived(&self.get(RefKind::Config, project, root), prefix);
                if kind == RefKind::Guard
                    && project
                        .read_file("composer.json")
                        .is_ok_and(|c| c.contains("laravel/sanctum"))
                    && !entries.iter().any(|e| e.key == "sanctum")
                {
                    entries.push(Entry::new(
                        "sanctum",
                        Some("Laravel Sanctum".into()),
                        "",
                        Range::default(),
                    ));
                }
                entries
            }
            None if kind == RefKind::QueueName => {
                let config = self.get(RefKind::Config, project, root);
                packages::queues(project, root, &config)
            }
            None if kind == RefKind::SocialiteDriver => {
                packages::socialite(&self.get(RefKind::Config, project, root))
            }
            None if kind == RefKind::Rule => {
                if !self.has_framework(root) {
                    self.load_framework(project, root);
                }
                rules::entries(&self.framework(root))
            }
            None if kind == RefKind::Middleware => {
                if !self.has_framework(root) {
                    self.load_framework(project, root);
                }
                middleware::index(project, root, &self.framework(root))
            }
            None => build(kind, project, root, &self.locale),
        });
        let took = started.elapsed().as_millis();
        if took > SLOW_INDEX_MS {
            crate::audit::warn(
                "index",
                format!(
                    "indexing {} took {took} ms ({} entries)",
                    kind.label(),
                    entries.len()
                ),
            );
        }
        self.built.insert(key, entries.clone());
        entries
    }

    pub fn warm_until(&mut self, project: &Project, root: &str, deadline: Instant) -> bool {
        self.load_framework(project, root);
        for kind in RefKind::ALL {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return false;
            }
            // Multi-module Route/Model indexes are built on demand. Starting them
            // inside a short warm-up slice can exhaust WASM fuel mid-call.
            if remaining < std::time::Duration::from_millis(400)
                && matches!(
                    kind,
                    RefKind::Route
                        | RefKind::RouteAction
                        | RefKind::Model
                        | RefKind::Relation
                        | RefKind::Scope
                        | RefKind::Pivot
                )
            {
                continue;
            }
            // Heavy multi-file repo scans are deferred during tiny event slices so
            // background events never starve interactive editor providers past 50ms.
            if remaining < std::time::Duration::from_millis(200)
                && matches!(
                    kind,
                    RefKind::Table
                        | RefKind::Column
                        | RefKind::Controller
                        | RefKind::View
                        | RefKind::Translation
                        | RefKind::Ability
                        | RefKind::RateLimiter
                        | RefKind::Component
                        | RefKind::Livewire
                        | RefKind::InertiaPage
                        | RefKind::Section
                        | RefKind::Stack
                        | RefKind::Asset
                        | RefKind::OpenApi
                        | RefKind::TokenAbility
                        | RefKind::Channel
                        | RefKind::Command
                        | RefKind::Role
                        | RefKind::Permission
                        | RefKind::Directive
                )
            {
                continue;
            }
            self.get(kind, project, root);
        }
        true
    }

    pub fn invalidate(&mut self, root: &str, path: &str) -> bool {
        if is_framework_manifest(rel(root, path)) {
            self.frameworks.remove(root);
        }
        let kinds = RefKind::affected_by(rel(root, path));
        if kinds.contains(&RefKind::Model) {
            self.model_sources.remove(root);
        }
        for kind in &kinds {
            self.built.remove(&(root.to_owned(), *kind));
        }
        !kinds.is_empty()
    }

    pub fn built_len(&self, root: &str, kind: RefKind) -> Option<usize> {
        self.built
            .get(&(root.to_owned(), kind))
            .map(|entries| entries.len())
    }

    pub fn clear(&mut self) {
        self.built.clear();
        self.frameworks.clear();
        self.model_sources.clear();
    }
}

fn is_framework_manifest(rel_path: &str) -> bool {
    matches!(
        rel_path.replace('\\', "/").as_str(),
        "composer.lock" | "vendor/composer/installed.json"
    )
}

fn derived(config: &[Entry], prefix: &str) -> Vec<Entry> {
    config
        .iter()
        .filter_map(|e| {
            let name = e.key.strip_prefix(prefix)?.strip_prefix('.')?;
            (!name.contains('.')).then(|| Entry {
                key: name.to_owned(),
                detail: Some(e.key.clone()),
                location: e.location.clone(),
            })
        })
        .collect()
}

fn build(kind: RefKind, project: &Project, root: &str, locale: &str) -> Vec<Entry> {
    match kind {
        RefKind::Config => config::index(project, root),
        RefKind::Route | RefKind::RouteAction => Vec::new(),
        RefKind::View => views::index(project, root),
        RefKind::Env => env::index(project, root),
        RefKind::Translation => lang::index(project, root, locale),
        RefKind::Ability => auth::abilities(project, root),
        RefKind::RateLimiter => auth::rate_limiters(project, root),
        RefKind::Table | RefKind::Column => Vec::new(),
        RefKind::Model | RefKind::Relation | RefKind::Scope | RefKind::Pivot => Vec::new(),
        RefKind::Controller => classes::controller_methods(project, root),
        RefKind::Component => blade::components(project, root),
        RefKind::Livewire => blade::livewire(project, root),
        RefKind::InertiaPage => assets::inertia_pages(project, root),
        RefKind::Section => blade::sections(project, root),
        RefKind::Stack => blade::stacks(project, root),
        RefKind::Asset => assets::assets(project, root),
        RefKind::OpenApi => openapi::index(project, root),
        RefKind::TokenAbility => packages::token_abilities(project, root),
        RefKind::Channel => packages::channels(project, root),
        RefKind::Command => packages::commands(project, root),
        RefKind::Role => packages::roles(project, root),
        RefKind::Permission => packages::permissions(project, root),
        RefKind::Directive => blade::custom_directives(project, root),
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_model_files_invalidate_models_and_relations() {
        let kinds = RefKind::affected_by("app/Http/Controllers/OrderController.php");
        assert!(!kinds.contains(&RefKind::Model) && !kinds.contains(&RefKind::Relation));
        assert!(kinds.contains(&RefKind::Controller));
        for path in [
            "app/Models/Order.php",
            "app/Infrastructure/Persistence/Models/Order.php",
        ] {
            let kinds = RefKind::affected_by(path);
            assert!(
                kinds.contains(&RefKind::Model) && kinds.contains(&RefKind::Relation),
                "{path}"
            );
        }
    }
}
