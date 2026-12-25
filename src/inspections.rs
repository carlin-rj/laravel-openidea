use crate::Laravel;
use crate::audit::Logged;
use crate::checks::{self, Columns, Enabled, Facts, Finding, ModelFacts, Parts};
use crate::index::RefKind;
use crate::project::{Lines, project_of};
use openidea_plugin::providers::{CodeAction, Document};
use openidea_plugin::{Diagnostic, Project, Severity, TextEdit, host};
use std::collections::BTreeMap;

fn file_name(path: &str) -> &str {
    path.rsplit(['/', '\\']).next().unwrap_or(path)
}

fn partner(path: &str) -> Option<(String, bool)> {
    let name = file_name(path);
    let dir = &path[..path.len() - name.len()];
    match name {
        ".env" => Some((format!("{dir}.env.example"), false)),
        ".env.example" => Some((format!("{dir}.env"), true)),
        _ => None,
    }
}

fn env_key(value: &str) -> Option<String> {
    let (at, _) = value
        .match_indices("env(")
        .find(|(i, _)| !value[..*i].ends_with(|c: char| c.is_ascii_alphanumeric() || c == '_'))?;
    let rest = value[at + 4..].trim_start();
    let quote = rest.chars().next().filter(|c| *c == '\'' || *c == '"')?;
    let key = rest[1..].split(quote).next()?;
    (!key.is_empty()).then(|| key.to_owned())
}

fn setting(name: &str) -> bool {
    host::setting_bool(name).unwrap_or(true)
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

fn inspection_settings() -> (Enabled, bool, u8) {
    let enabled = Enabled {
        columns: setting("unknownColumnInspection"),
        env: setting("envCallInspection"),
        fillable: setting("fillableInspection"),
        n_plus_one: setting("nPlusOneInspection"),
        duplicate_keys: setting("duplicateKeyInspection"),
        enum_values: setting("enumValueInspection"),
        security: setting("securityInspection"),
    };
    let upgrade = setting("upgradeInspection");
    let mask = u8::from(enabled.columns)
        | (u8::from(enabled.env) << 1)
        | (u8::from(enabled.fillable) << 2)
        | (u8::from(enabled.n_plus_one) << 3)
        | (u8::from(enabled.duplicate_keys) << 4)
        | (u8::from(enabled.enum_values) << 5)
        | (u8::from(enabled.security) << 6)
        | (u8::from(upgrade) << 7);
    (enabled, upgrade, mask)
}

impl Laravel {
    pub(crate) fn cached_facts(&mut self, project: &Project, root: &str) -> std::rc::Rc<Parts> {
        if let Some(facts) = self.facts_cache.get(root) {
            return facts.clone();
        }
        let facts = std::rc::Rc::new(self.check_facts(project, root));
        self.facts_cache.insert(root.to_owned(), facts.clone());
        facts
    }

    pub(crate) fn facts_ready(&self, root: &str) -> bool {
        self.facts_cache.contains_key(root)
    }

    fn check_facts(&mut self, project: &Project, root: &str) -> Parts {
        let mut relations_by_model: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for e in self.cache.get(RefKind::Relation, project, root).iter() {
            if let Some((m, r)) = e.key.split_once('.') {
                relations_by_model
                    .entry(m.to_owned())
                    .or_default()
                    .push(r.to_owned());
            }
        }
        let psr4 = crate::casts::psr4(&project.read_file("composer.json").unwrap_or_default());
        let model_entries = self.cache.get(RefKind::Model, project, root);
        let model_sources = self.cache.model_sources(root);
        let mut enum_cache = crate::enums::EnumCache::new();
        let models: Vec<ModelFacts> = model_entries
            .iter()
            .filter_map(|e| {
                let table = e.detail.as_deref()?.strip_prefix("table ")?.to_owned();
                let source = model_sources
                    .as_ref()
                    .and_then(|s| s.get(&e.location.path).cloned())
                    .or_else(|| crate::project::read_listed(project, &e.location.path).ok())
                    .unwrap_or_default();
                let relations = relations_by_model.get(&e.key).cloned().unwrap_or_default();
                Some(ModelFacts {
                    name: e.key.clone(),
                    table,
                    path: e.location.path.clone(),
                    enums: crate::enums::of_model_cached(project, &psr4, &source, &mut enum_cache),
                    source,
                    relations,
                })
            })
            .collect();
        let mut columns: Columns = BTreeMap::new();
        for e in self.cache.get(RefKind::Column, project, root).iter() {
            if let Some((t, c)) = e.key.split_once('.') {
                columns
                    .entry(t.to_owned())
                    .or_default()
                    .insert(c.to_owned());
            }
        }
        let ide_helper = self.ide_helper_index(project, root);
        for model in &models {
            let (ns, _) = crate::indexer::imports(&model.source);
            let fqn = if ns.is_empty() {
                model.name.clone()
            } else {
                format!("{ns}\\{}", model.name)
            };
            let rel_names: std::collections::BTreeSet<String> = model
                .relations
                .iter()
                .map(|r| r.to_ascii_lowercase())
                .collect();
            let cols = columns.entry(model.table.clone()).or_default();
            for prop in ide_helper.get(&fqn, &model.name) {
                if !rel_names.contains(&prop.name.to_ascii_lowercase()) {
                    cols.insert(prop.name.clone());
                }
            }
            for (name, _, _) in crate::eloquent::phpdoc_properties(&model.source) {
                if !rel_names.contains(&name.to_ascii_lowercase()) {
                    cols.insert(name);
                }
            }
            for (name, _) in crate::eloquent::fillable_fields(&model.source) {
                cols.insert(name);
            }
            for (name, _, _) in crate::eloquent::cast_fields(&model.source) {
                cols.insert(name);
            }
        }
        let mut sources: BTreeMap<String, String> = BTreeMap::new();
        let config_env = self
            .cache
            .get(RefKind::Config, project, root)
            .iter()
            .filter_map(|e| {
                let source = sources.entry(e.location.path.clone()).or_insert_with(|| {
                    crate::project::read_listed(project, &e.location.path).unwrap_or_default()
                });
                let line = source.lines().nth(e.location.range.start.line as usize)?;
                let value = line.split_once("=>").map_or(line, |(_, v)| v);
                env_key(value).map(|k| (e.key.clone(), k))
            })
            .collect();
        (models, columns, config_env)
    }

    pub(crate) fn cached_findings(
        &mut self,
        project: &Project,
        root: &str,
        path: &str,
        text: &str,
    ) -> std::rc::Rc<Vec<Finding>> {
        if !path.ends_with(".php") || path.ends_with(".blade.php") {
            return std::rc::Rc::new(self.findings(project, root, path, text));
        }
        let (enabled, upgrade, mask) = inspection_settings();
        if mask == 0 {
            return std::rc::Rc::new(Vec::new());
        }
        let len = text.len();
        let hash = fnv1a_64(text.as_bytes());
        if let Some((c_len, c_hash, c_mask, cached)) = self.findings_cache.get(path)
            && *c_len == len
            && *c_hash == hash
            && *c_mask == mask
        {
            return cached.clone();
        }
        let computed =
            std::rc::Rc::new(self.findings_php(project, root, path, text, enabled, upgrade));
        if self.findings_cache.len() >= 16 {
            self.findings_cache.clear();
        }
        self.findings_cache
            .insert(path.to_owned(), (len, hash, mask, computed.clone()));
        computed
    }

    fn findings_php(
        &mut self,
        project: &Project,
        root: &str,
        path: &str,
        text: &str,
        enabled: Enabled,
        upgrade: bool,
    ) -> Vec<Finding> {
        let facts = self.cached_facts(project, root);
        let (models, columns, config_env) = &*facts;
        let rel = crate::project::rel(root, path).replace('\\', "/");
        let mut out = checks::php(
            text,
            &Facts {
                path,
                rel_path: &rel,
                models,
                columns,
                config_env,
                enabled,
            },
        );
        if upgrade && let Some(installed) = self.installed_major(project, root) {
            let composer = if installed == 12 {
                project.read_file("composer.json").unwrap_or_default()
            } else {
                String::new()
            };
            out.extend(crate::upgrade::findings(
                text, path, &rel, &composer, installed,
            ));
            out.sort_by_key(|f| (f.start, f.end));
        }
        out
    }

    pub(crate) fn findings(
        &mut self,
        project: &Project,
        root: &str,
        path: &str,
        text: &str,
    ) -> Vec<Finding> {
        if let Some((other, example)) = partner(path) {
            if !setting("envKeysInspection") {
                return Vec::new();
            }
            return match project.read_file(&other) {
                Ok(other_text) => checks::dotenv(path, text, &other, &other_text, example),
                Err(_) => Vec::new(),
            };
        }
        if path.ends_with(".blade.php") {
            return if setting("securityInspection") {
                crate::security::blade(text, path)
            } else {
                Vec::new()
            };
        }
        if !path.ends_with(".php") {
            return Vec::new();
        }
        let (enabled, upgrade, mask) = inspection_settings();
        if mask == 0 {
            return Vec::new();
        }
        self.findings_php(project, root, path, text, enabled, upgrade)
    }

    pub(crate) fn installed_major(&mut self, project: &Project, root: &str) -> Option<u32> {
        let status = self
            .statuses
            .entry(root.to_owned())
            .or_insert_with(|| {
                crate::project::laravel_version(project)
                    .map_or("Laravel".to_owned(), |v| format!("Laravel {v}"))
            })
            .clone();
        crate::upgrade::major(status.strip_prefix("Laravel ")?)
    }

    pub(crate) fn finding_diagnostics(text: &str, findings: &[Finding]) -> Vec<Diagnostic> {
        let lines = Lines::new(text);
        findings
            .iter()
            .map(|f| {
                Diagnostic::new(
                    lines.range(text, f.start, f.end),
                    if f.info {
                        Severity::Info
                    } else {
                        Severity::Warning
                    },
                    f.message.clone(),
                )
                .code(f.code)
            })
            .collect()
    }

    pub(crate) fn publish_env(&mut self, path: &str) -> bool {
        let Some((other, _)) = partner(path) else {
            return false;
        };
        let Some((project, root)) = self.laravel_project(path) else {
            return true;
        };
        for p in [path.to_owned(), other] {
            let (items, exists) = match project.read_file(&p) {
                Ok(text) => {
                    let found = self.findings(&project, &root, &p, &text);
                    (Self::finding_diagnostics(&text, &found), true)
                }
                Err(_) => (Vec::new(), false),
            };
            let published = host::publish_diagnostics(&p, &items);
            if exists {
                published.or_error(&format!("publishing diagnostics for {p}"));
            }
        }
        true
    }

    pub(crate) fn fix_actions(
        &mut self,
        project: &Project,
        root: &str,
        doc: &Document,
        cursor: usize,
    ) -> Vec<CodeAction> {
        let findings = self.cached_findings(project, root, &doc.path, &doc.text);
        let mut out = Vec::new();
        for f in findings
            .iter()
            .filter(|f| f.start <= cursor && cursor <= f.end)
        {
            for fix in &f.fixes {
                let mut files: Vec<(String, Vec<TextEdit>)> = Vec::new();
                for edit in &fix.edits {
                    let text = if edit.path == doc.path {
                        doc.text.clone()
                    } else {
                        project_of(&edit.path)
                            .and_then(|p| p.read_file(&edit.path).ok())
                            .unwrap_or_default()
                    };
                    let range = Lines::new(&text).range(
                        &text,
                        edit.start.min(text.len()),
                        edit.end.min(text.len()),
                    );
                    let item = TextEdit {
                        range,
                        text: edit.text.clone(),
                    };
                    match files.iter_mut().find(|(p, _)| *p == edit.path) {
                        Some((_, edits)) => edits.push(item),
                        None => files.push((edit.path.clone(), vec![item])),
                    }
                }
                out.push(CodeAction {
                    title: fix.title.clone(),
                    kind: Some("quickfix".into()),
                    preferred: out.is_empty(),
                    edits: files,
                    data: None,
                });
            }
        }
        out
    }
}
