use crate::hierarchy::{self, ProjectSymbol};
use crate::index::RefKind;
use crate::php;
use crate::project::{Lines, find, join, read_listed, rel};
use crate::refs::{self, Want};
use crate::resources::{self, Scan};
use crate::usages::{self, GLOBS};
use openidea_plugin::{Location, Project, Range};
use std::collections::BTreeMap;
use std::rc::Rc;
use std::time::{Duration, Instant};

const LIMIT: u32 = 20_000;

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
            || matches!(rel_path, "bootstrap/app.php" | "bootstrap/providers.php"))
}

#[derive(Default)]
pub struct Store {
    listed: bool,
    pending: Vec<String>,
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

    fn list(&mut self, project: &Project, root: &str) {
        let mut paths: Vec<String> = GLOBS
            .iter()
            .flat_map(|glob| find(project, root, glob, LIMIT))
            .map(|p| rel(root, &p).replace('\\', "/"))
            .filter(|r| !r.starts_with("bootstrap/cache/"))
            .collect();
        paths.sort();
        paths.dedup();
        paths.reverse();
        self.pending = paths;
        self.listed = true;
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
        if !self.listed {
            self.list(project, root);
        }
        while let Some(rel_path) = self.pending.pop() {
            let text = read_listed(project, &crate::project::join(root, &rel_path)).ok();
            self.put(&rel_path, text.as_deref());
            if started.elapsed() >= budget {
                break;
            }
        }
        self.ready()
    }

    pub fn update(&mut self, project: &Project, root: &str, path: &str) {
        let rel_path = rel(root, path).replace('\\', "/");
        if !usages::indexed(&rel_path) {
            return;
        }
        self.pending.retain(|p| *p != rel_path);
        let text = project.read_file(path).ok();
        self.put(&rel_path, text.as_deref());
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
}
