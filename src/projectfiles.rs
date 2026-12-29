use crate::hierarchy::{self, ProjectSymbol};
use crate::index::RefKind;
use crate::modules;
use crate::php;
use crate::project::{Lines, find, join, read_listed, rel};
use crate::refs::{self, Want};
use crate::resources::{self, Scan};
use crate::usages::{self, GLOBS};
use openidea_plugin::{Location, Project, Range};
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;
use std::time::{Duration, Instant};

const LIMIT: u32 = 20_000;
const VENDOR_CONFIG_FILE_LIMIT: u32 = 80;
const MAX_SLICE_BYTES: usize = 450_000;

fn is_priority_module_path(rel_path: &str) -> bool {
    [
        "/Http/Controllers/",
        "/Providers/",
        "/Http/Requests/",
        "/Http/Resources/",
        "/Enums/",
        "/Observers/",
        "/Events/",
        "/Listeners/",
        "/Policies/",
        "/Rules/",
        "/Casts/",
        "/Services/",
    ]
    .iter()
    .any(|part| rel_path.contains(part))
}

pub fn scanned(rel_path: &str) -> bool {
    rel_path.ends_with(".php")
        && !rel_path.ends_with(".blade.php")
        && ([
            "app/",
            "database/factories/",
            "database/seeders/",
            "routes/",
        ]
        .iter()
        .any(|dir| rel_path.starts_with(dir))
            || matches!(rel_path, "bootstrap/app.php" | "bootstrap/providers.php")
            || modules::is_scanned_path(rel_path))
}

#[derive(Default)]
pub struct Store {
    listed: bool,
    globs_prepared: bool,
    pending_globs: Vec<String>,
    pending_mod_globs: bool,
    core_listed: Vec<String>,
    roots_loaded: bool,
    modules_loaded: bool,
    module_roots: Vec<String>,
    pending: Vec<String>,
    extra_roots: Vec<String>,
    vendor_config_done: BTreeSet<String>,
    module_config_done: BTreeSet<String>,
    usages: usages::Index,
    scans: BTreeMap<String, Scan>,
    file_symbols: BTreeMap<String, Vec<ProjectSymbol>>,
    config_usages: BTreeMap<String, Vec<(String, Range)>>,
    merged: Option<Rc<Scan>>,
    symbols: Option<Rc<Vec<ProjectSymbol>>>,
}

pub fn extract_config_usages(rel_path: &str, text: &str) -> Vec<(String, Range)> {
    if !text
        .as_bytes()
        .windows(6)
        .any(|w| w.eq_ignore_ascii_case(b"config"))
    {
        return Vec::new();
    }
    let scope = crate::scope_of(text);
    let lines = Lines::new(text);
    let mut out = Vec::new();
    for arg in php::args_in(text, rel_path.ends_with(".blade.php")) {
        for seg in refs::segments(&arg, &scope) {
            if seg.want == Want::Kind(RefKind::Config)
                && let Some(key) = arg.value.get(seg.start..seg.end)
            {
                let range = lines.range(text, arg.start + seg.start, arg.start + seg.end);
                out.push((key.to_owned(), range));
            }
        }
    }
    out
}

impl Store {
    pub fn ready(&self) -> bool {
        self.listed && self.pending.is_empty()
    }

    pub fn ensure_modules(&mut self, project: &Project, root: &str) {
        if self.modules_loaded {
            return;
        }
        self.module_roots = modules::enabled_names(project, root)
            .into_iter()
            .map(|name| format!("Modules/{name}/"))
            .collect();
        self.modules_loaded = true;
    }

    pub fn tracks(&self, rel_path: &str) -> bool {
        if !self.module_roots.is_empty() && modules::is_module_path(rel_path) {
            return (rel_path.ends_with(".php") || rel_path.ends_with(".blade.php"))
                && self
                    .module_roots
                    .iter()
                    .any(|prefix| rel_path.starts_with(prefix));
        }
        usages::indexed_in(rel_path, &self.extra_roots)
    }

    fn list_step(
        &mut self,
        project: &Project,
        root: &str,
        started: Instant,
        budget: Duration,
    ) -> bool {
        if !self.globs_prepared {
            self.roots_loaded = false;
            self.ensure_roots(project);
            self.modules_loaded = false;
            self.ensure_modules(project, root);
            let mut globs: Vec<String> = GLOBS.iter().map(|g| (*g).to_owned()).collect();
            for dir in &self.extra_roots {
                if !self.module_roots.is_empty() && dir.starts_with("Modules/") {
                    continue;
                }
                globs.push(format!("{dir}**/*.php"));
            }
            globs.sort();
            globs.dedup();
            globs.reverse();
            self.pending_globs = globs;
            self.pending_mod_globs = !self.module_roots.is_empty();
            self.core_listed.clear();
            self.globs_prepared = true;
        }
        while let Some(glob) = self.pending_globs.pop() {
            for path in find(project, root, &glob, LIMIT) {
                let r = rel(root, &path).replace('\\', "/");
                if !r.starts_with("bootstrap/cache/") {
                    self.core_listed.push(r);
                }
            }
            if !budget.is_zero() && started.elapsed() >= budget {
                return false;
            }
        }
        if self.pending_mod_globs {
            let mut core = std::mem::take(&mut self.core_listed);
            core.sort();
            core.dedup();
            core.reverse();

            let mut mod_paths: Vec<String> =
                modules::find_in_enabled(project, root, "**/*.php", LIMIT)
                    .into_iter()
                    .map(|p| rel(root, &p).replace('\\', "/"))
                    .collect();
            mod_paths.sort();
            mod_paths.dedup();
            let (mut mod_priority, mut mod_rest): (Vec<String>, Vec<String>) = mod_paths
                .into_iter()
                .partition(|p| is_priority_module_path(p));
            mod_rest.reverse();
            mod_priority.reverse();

            // Pop order (from back): core Laravel files -> priority module classes -> rest of modules.
            mod_rest.extend(mod_priority);
            mod_rest.extend(core);
            self.pending = mod_rest;
            self.pending_mod_globs = false;
            self.listed = true;
            if !budget.is_zero() && started.elapsed() >= budget {
                return false;
            }
        } else {
            let mut core = std::mem::take(&mut self.core_listed);
            core.sort();
            core.dedup();
            core.reverse();
            self.pending = core;
            self.listed = true;
        }
        true
    }

    fn put(&mut self, rel_path: &str, text: Option<&str>) {
        self.merged = None;
        self.symbols = None;
        match text {
            Some(text) => {
                self.usages.set(rel_path, text);
                self.set_config_usages(rel_path, text);
                if scanned(rel_path) {
                    let scan = resources::scan_text(rel_path, text);
                    self.file_symbols
                        .insert(rel_path.to_owned(), hierarchy::project_symbols(&scan));
                    self.scans.insert(rel_path.to_owned(), scan);
                }
            }
            None => {
                self.usages.remove(rel_path);
                self.config_usages.remove(rel_path);
                self.scans.remove(rel_path);
                self.file_symbols.remove(rel_path);
            }
        }
    }

    pub fn advance(&mut self, project: &Project, root: &str, budget: Duration) -> bool {
        let started = Instant::now();
        if !self.listed && !self.list_step(project, root, started, budget) {
            return false;
        }
        let max_bytes = if budget <= Duration::from_millis(30) {
            120_000
        } else {
            MAX_SLICE_BYTES
        };
        let mut bytes = 0usize;
        while let Some(rel_path) = self.pending.pop() {
            let text = read_listed(project, &crate::project::join(root, &rel_path)).ok();
            if let Some(t) = text.as_deref() {
                bytes += t.len();
            }
            self.put(&rel_path, text.as_deref());
            if started.elapsed() >= budget || (!budget.is_zero() && bytes >= max_bytes) {
                break;
            }
        }
        self.ready()
    }

    pub fn ensure_roots(&mut self, project: &Project) {
        if self.roots_loaded {
            return;
        }
        let composer = project.read_file("composer.json").unwrap_or_default();
        self.extra_roots = usages::psr4_roots(&composer);
        self.roots_loaded = true;
    }

    pub fn update(&mut self, project: &Project, root: &str, path: &str) {
        let rel_path = rel(root, path).replace('\\', "/");
        if matches!(rel_path.as_str(), "composer.json" | "modules_statuses.json") {
            self.roots_loaded = false;
            self.modules_loaded = false;
            self.listed = false;
            self.globs_prepared = false;
            self.pending_globs.clear();
            self.pending_mod_globs = false;
            self.core_listed.clear();
            self.module_config_done.clear();
            return;
        }
        self.ensure_roots(project);
        self.ensure_modules(project, root);
        if !self.tracks(&rel_path) {
            return;
        }
        self.pending.retain(|p| *p != rel_path);
        let text = project.read_file(path).ok();
        self.put(&rel_path, text.as_deref());
    }

    /// Lazily index `config('name…')` usages inside the vendor package that publishes
    /// `config/{name}.php`. Kept out of install-time indexing for WASM fuel budgets.
    pub fn ensure_vendor_config_usages(&mut self, project: &Project, root: &str, name: &str) {
        let name = name.rsplit('.').next().unwrap_or(name);
        if name.is_empty() || !self.vendor_config_done.insert(name.to_owned()) {
            return;
        }
        let mut read = 0u32;
        for scan_root in usages::vendor_config_scan_roots(project, root, name) {
            for path in find(
                project,
                root,
                &format!("{scan_root}**/*.php"),
                VENDOR_CONFIG_FILE_LIMIT,
            ) {
                if read >= VENDOR_CONFIG_FILE_LIMIT {
                    return;
                }
                let rel_path = rel(root, &path).replace('\\', "/");
                let Ok(text) = read_listed(project, &path) else {
                    continue;
                };
                if !text.contains(name) {
                    continue;
                }
                read += 1;
                self.set_config_usages(&rel_path, &text);
            }
        }
    }

    /// Lazily index `config(...)` usages inside one module when jumping from a
    /// key inside `Modules/{module}/Config/` or `config/` before background
    /// scanning reaches `Modules/`.
    pub fn ensure_module_config_usages(&mut self, project: &Project, root: &str, module: &str) {
        if module.is_empty() || !self.module_config_done.insert(module.to_owned()) {
            return;
        }
        let glob = format!("Modules/{module}/**/*.php");
        for path in find(project, root, &glob, 500) {
            let rel_path = rel(root, &path).replace('\\', "/");
            let inner = rel_path
                .strip_prefix(&format!("Modules/{module}/"))
                .unwrap_or("");
            if inner.starts_with("Config/")
                || inner.starts_with("config/")
                || inner.starts_with("Database/")
                || inner.starts_with("database/")
                || inner.starts_with("Tests/")
                || inner.starts_with("tests/")
            {
                continue;
            }
            if let Ok(text) = read_listed(project, &path) {
                self.set_config_usages(&rel_path, &text);
            }
        }
    }

    pub fn files_using(&self, word: &str, except: &str) -> Vec<(String, u32)> {
        self.usages.files_using(word, except)
    }

    pub fn set_config_usages(&mut self, rel_path: &str, text: &str) {
        let usages = extract_config_usages(rel_path, text);
        if usages.is_empty() {
            self.config_usages.remove(rel_path);
        } else {
            self.config_usages.insert(rel_path.to_owned(), usages);
        }
    }

    pub fn config_usages(&self, root: &str, key: &str, skip_rel: &str) -> Vec<Location> {
        let prefix = format!("{key}.");
        let mut out = Vec::new();
        for (rel_path, entries) in &self.config_usages {
            if rel_path == skip_rel {
                continue;
            }
            let full = join(root, rel_path);
            for (used, range) in entries {
                if used == key || used.starts_with(&prefix) {
                    out.push(Location {
                        path: full.clone(),
                        range: *range,
                    });
                }
            }
        }
        out
    }

    pub fn scan(&mut self) -> Rc<Scan> {
        if let Some(merged) = &self.merged {
            return merged.clone();
        }
        let mut out = Scan::default();
        for part in self.scans.values() {
            out.symbols.extend(part.symbols.iter().cloned());
            out.calls.extend(part.calls.iter().cloned());
        }
        let merged = Rc::new(out);
        self.merged = Some(merged.clone());
        merged
    }

    pub fn symbols(&mut self) -> Rc<Vec<ProjectSymbol>> {
        if let Some(symbols) = &self.symbols {
            return symbols.clone();
        }
        let symbols: Rc<Vec<ProjectSymbol>> =
            Rc::new(self.file_symbols.values().flatten().cloned().collect());
        self.symbols = Some(symbols.clone());
        symbols
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use openidea_plugin::mock::MockHost;

    #[test]
    fn reads_the_project_in_slices_and_updates_one_file() {
        let host = MockHost::install();
        host.add_file("artisan", "");
        host.add_file(
            "app/Models/User.php",
            "<?php\nnamespace App\\Models;\nclass User extends Model {}\n",
        );
        host.add_file(
            "app/Http/Controllers/A.php",
            "<?php\nnamespace App\\Http\\Controllers;\nclass A { public function b() { return User::all(); } }\n",
        );
        host.add_file("tests/Feature/UserTest.php", "<?php\nUser::factory();\n");
        let project = crate::project::project_of("/project/artisan").unwrap();
        let mut store = Store::default();
        assert!(!store.advance(&project, "/project", Duration::ZERO));
        while !store.advance(&project, "/project", Duration::ZERO) {}
        assert_eq!(store.files_using("User", "app/Models/User.php").len(), 2);
        assert_eq!(store.scan().symbols.len(), 2);
        assert_eq!(store.symbols().len(), 2);
        host.add_file(
            "app/Http/Controllers/A.php",
            "<?php\nnamespace App\\Http\\Controllers;\nclass A {}\n",
        );
        store.update(&project, "/project", "/project/app/Http/Controllers/A.php");
        assert_eq!(store.files_using("User", "app/Models/User.php").len(), 1);
        assert_eq!(store.scan().symbols.len(), 2);
    }

    #[test]
    fn indexes_and_updates_config_usages() {
        let host = MockHost::install();
        host.add_file("artisan", "");
        host.add_file("config/app.php", "<?php\nreturn ['name' => 'App'];\n");
        host.add_file(
            "app/Services/Mailer.php",
            "<?php\nclass Mailer {\n    public function f() {\n        config('app.name');\n        Config::get('app.mail.from');\n    }\n}\n",
        );
        host.add_file("resources/views/a.blade.php", "{{ config('app.name') }}\n");
        let project = crate::project::project_of("/project/artisan").unwrap();
        let mut store = Store::default();
        while !store.advance(&project, "/project", Duration::ZERO) {}
        let names = store.config_usages("/project", "app.name", "config/app.php");
        assert_eq!(names.len(), 2);
        let mails = store.config_usages("/project", "app.mail", "config/app.php");
        assert_eq!(mails.len(), 1);
        host.add_file(
            "app/Services/Mailer.php",
            "<?php\nclass Mailer { public function f() {} }\n",
        );
        store.update(&project, "/project", "/project/app/Services/Mailer.php");
        assert_eq!(
            store
                .config_usages("/project", "app.name", "config/app.php")
                .len(),
            1
        );
        assert!(
            store
                .config_usages("/project", "app.mail", "config/app.php")
                .is_empty()
        );
    }

    #[test]
    fn indexes_config_usages_under_composer_psr4_paths() {
        let host = MockHost::install();
        host.add_file("artisan", "");
        host.add_file(
            "composer.json",
            r#"{"require":{"laravel/framework":"^11.0"},"autoload":{"psr-4":{"App\\":"app/","Acme\\Carriers\\":"packages/carriers/"}}}"#,
        );
        host.add_file(
            "config/carriers.php",
            "<?php\nreturn [\n    'express' => [\n        'vn' => ['url' => 'https://vn.example.test'],\n        'my' => ['url' => 'https://my.example.test'],\n        'my_v2' => ['url' => 'https://my2.example.test'],\n    ],\n];\n",
        );
        host.add_file(
            "packages/carriers/Client.php",
            "<?php\nnamespace Acme\\Carriers;\nclass Client {\n    public function vn() { return config('carriers.express.vn'); }\n    public function my() { return config('carriers.express.my'); }\n    public function myV2() { return config('carriers.express.my_v2'); }\n}\n",
        );
        let project = crate::project::project_of("/project/artisan").unwrap();
        let mut store = Store::default();
        while !store.advance(&project, "/project", Duration::ZERO) {}
        let lines = |key: &str| {
            store
                .config_usages("/project", key, "config/carriers.php")
                .into_iter()
                .map(|l| {
                    (
                        l.path.trim_start_matches("/project/").to_owned(),
                        l.range.start.line,
                    )
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(
            lines("carriers.express.vn"),
            [("packages/carriers/Client.php".into(), 3)]
        );
        assert_eq!(
            lines("carriers.express.my"),
            [("packages/carriers/Client.php".into(), 4)]
        );
        assert_eq!(
            lines("carriers.express.my_v2"),
            [("packages/carriers/Client.php".into(), 5)]
        );
    }

    #[test]
    fn indexes_config_usages_in_vendor_packages_that_publish_the_file() {
        let host = MockHost::install();
        host.add_file("artisan", "#!/usr/bin/env php\n");
        host.add_file(
            "composer.json",
            r#"{"require":{"laravel/framework":"^11.0"}}"#,
        );
        host.add_file(
            "config/n-plus-one-monitor.php",
            "<?php\nreturn ['webhook' => null, 'threshold' => 5];\n",
        );
        host.add_file(
            "vendor/acme/monitor/src/Config/n-plus-one-monitor.php",
            "<?php\nreturn ['webhook' => null];\n",
        );
        host.add_file(
            "vendor/acme/monitor/src/MonitorServiceProvider.php",
            "<?php\nnamespace Acme\\Monitor;\nclass MonitorServiceProvider {\n    public function boot() {\n        config('n-plus-one-monitor.webhook');\n        config('n-plus-one-monitor.threshold', 3);\n    }\n}\n",
        );
        let project = crate::project::project_of("/project/artisan").unwrap();
        let mut store = Store::default();
        while !store.advance(&project, "/project", Duration::ZERO) {}
        assert!(
            store
                .config_usages(
                    "/project",
                    "n-plus-one-monitor.webhook",
                    "config/n-plus-one-monitor.php"
                )
                .is_empty()
        );
        store.ensure_vendor_config_usages(&project, "/project", "n-plus-one-monitor");
        let lines = |key: &str| {
            store
                .config_usages("/project", key, "config/n-plus-one-monitor.php")
                .into_iter()
                .map(|l| {
                    (
                        l.path.trim_start_matches("/project/").to_owned(),
                        l.range.start.line,
                    )
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(
            lines("n-plus-one-monitor.webhook"),
            [(
                "vendor/acme/monitor/src/MonitorServiceProvider.php".into(),
                4
            )]
        );
        assert_eq!(
            lines("n-plus-one-monitor.threshold"),
            [(
                "vendor/acme/monitor/src/MonitorServiceProvider.php".into(),
                5
            )]
        );
    }
}
