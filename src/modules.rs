use crate::project::{find, rel};
use openidea_plugin::Project;
use std::collections::{BTreeMap, BTreeSet};

const STATUSES: &str = "modules_statuses.json";
const DEFAULT_ROOT: &str = "Modules";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Module {
    pub name: String,
    pub root: String,
    pub namespace: String,
}

fn has_nwidart(project: &Project) -> bool {
    project
        .read_file("composer.json")
        .is_ok_and(|c| c.contains("nwidart/laravel-modules"))
        || project.exists(STATUSES).unwrap_or(false)
}

pub fn fallback_namespace(module: &str) -> String {
    format!("Modules\\{module}\\Http\\Controllers")
}

pub fn parse_module_namespace(provider: &str, module: &str) -> String {
    for line in provider.lines() {
        let trimmed = line.trim();
        let Some(rest) = trimmed
            .strip_prefix("protected $moduleNamespace")
            .or_else(|| trimmed.strip_prefix("protected string $moduleNamespace"))
        else {
            continue;
        };
        let Some(eq) = rest.find('=') else {
            continue;
        };
        let value = rest[eq + 1..].trim().trim_end_matches(';').trim();
        let quote = value.as_bytes().first().copied();
        if matches!(quote, Some(b'\'') | Some(b'"')) {
            let q = quote.unwrap() as char;
            if let Some(inner) = value.strip_prefix(q).and_then(|s| s.strip_suffix(q))
                && !inner.is_empty()
            {
                return inner.replace("\\\\", "\\");
            }
        }
    }
    fallback_namespace(module)
}

fn statuses(project: &Project) -> Option<BTreeMap<String, bool>> {
    let text = project.read_file(STATUSES).ok()?;
    let json: serde_json::Value = serde_json::from_str(&text).ok()?;
    let obj = json.as_object()?;
    let mut out = BTreeMap::new();
    for (name, value) in obj {
        out.insert(name.clone(), value.as_bool().unwrap_or(false));
    }
    Some(out)
}

/// Discover enabled `nwidart/laravel-modules` module names under `Modules/`.
pub fn enabled_names(project: &Project, root: &str) -> BTreeSet<String> {
    if !has_nwidart(project) {
        return BTreeSet::new();
    }
    if let Some(status) = statuses(project) {
        return status
            .into_iter()
            .filter(|(_, enabled)| *enabled)
            .map(|(name, _)| name)
            .collect();
    }
    let mut names = BTreeSet::new();
    for path in find(project, root, &format!("{DEFAULT_ROOT}/*/module.json"), 500) {
        let rel_path = rel(root, &path).replace('\\', "/");
        if let Some(name) = module_of_rel(&rel_path) {
            names.insert(name.to_owned());
        }
    }
    if names.is_empty() {
        for path in find(project, root, &format!("{DEFAULT_ROOT}/*"), 500) {
            let rel_path = rel(root, &path).replace('\\', "/");
            if let Some(name) = rel_path.strip_prefix(&format!("{DEFAULT_ROOT}/")) {
                let name = name.trim_matches('/');
                if !name.is_empty() && !name.contains('/') {
                    names.insert(name.to_owned());
                }
            }
        }
    }
    names
}

pub fn discover(project: &Project, root: &str) -> Vec<Module> {
    let names = enabled_names(project, root);
    let mut out = Vec::new();
    for name in names {
        let module_root = format!("{DEFAULT_ROOT}/{name}");
        let provider = format!("{module_root}/Providers/RouteServiceProvider.php");
        let namespace = match project.read_file(&provider) {
            Ok(text) => parse_module_namespace(&text, &name),
            Err(_) => fallback_namespace(&name),
        };
        out.push(Module {
            name,
            root: module_root,
            namespace,
        });
    }
    out
}

pub fn module_of_rel(rel_path: &str) -> Option<&str> {
    let rest = rel_path.strip_prefix("Modules/")?;
    let (name, _) = rest.split_once('/')?;
    (!name.is_empty()).then_some(name)
}

/// Find files matching `Modules/*/{suffix}` (or `Modules/{suffix}` when `suffix` starts with `**`)
/// in a single host `find()` call, filtered in memory to enabled modules.
pub fn find_in_enabled(project: &Project, root: &str, suffix: &str, limit: u32) -> Vec<String> {
    find_many_in_enabled(project, root, &[suffix], limit)
}

/// Find files matching multiple suffixes under enabled modules while computing
/// `enabled_names()` only once.
pub fn find_many_in_enabled(
    project: &Project,
    root: &str,
    suffixes: &[&str],
    limit: u32,
) -> Vec<String> {
    let enabled = enabled_names(project, root);
    if enabled.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    for suffix in suffixes {
        let glob = if suffix.starts_with("**") {
            format!("{DEFAULT_ROOT}/{suffix}")
        } else {
            format!("{DEFAULT_ROOT}/*/{suffix}")
        };
        for path in find(project, root, &glob, limit) {
            let rel_path = rel(root, &path).replace('\\', "/");
            if module_of_rel(&rel_path).is_some_and(|name| enabled.contains(name)) {
                out.push(path);
            }
        }
    }
    out
}

pub fn namespace_for_route_file(rel_path: &str, modules: &[Module]) -> Option<String> {
    let rel_path = rel_path.replace('\\', "/");
    modules.iter().find_map(|m| {
        let prefix = format!("{}/Routes/", m.root);
        rel_path.starts_with(&prefix).then(|| m.namespace.clone())
    })
}

pub fn module_for_controller<'a>(rel_path: &str, modules: &'a [Module]) -> Option<&'a Module> {
    let rel_path = rel_path.replace('\\', "/");
    modules.iter().find(|m| {
        let prefix = format!("{}/Http/Controllers/", m.root);
        rel_path.starts_with(&prefix)
    })
}

/// Map `Modules/{Name}/Http/Controllers/...` to that module's root and default namespace
/// without reading every module's `RouteServiceProvider`.
pub fn controller_route_source(rel_path: &str) -> Option<(String, String)> {
    let rel_path = rel_path.replace('\\', "/");
    let rest = rel_path.strip_prefix("Modules/")?;
    let (name, after) = rest.split_once('/')?;
    if !after.starts_with("Http/Controllers/") || name.is_empty() {
        return None;
    }
    Some((format!("Modules/{name}"), fallback_namespace(name)))
}

/// Map `Modules/{Name}/Routes/...` to that module's root and default namespace.
pub fn route_file_source(rel_path: &str) -> Option<(String, String)> {
    let rel_path = rel_path.replace('\\', "/");
    let rest = rel_path.strip_prefix("Modules/")?;
    let (name, after) = rest.split_once('/')?;
    if !after.starts_with("Routes/") || name.is_empty() {
        return None;
    }
    Some((format!("Modules/{name}"), fallback_namespace(name)))
}

pub fn is_route_or_controller_path(rel_path: &str) -> bool {
    controller_route_source(rel_path).is_some() || route_file_source(rel_path).is_some()
}

pub fn is_module_path(rel_path: &str) -> bool {
    let rel_path = rel_path.replace('\\', "/");
    rel_path.starts_with(&format!("{DEFAULT_ROOT}/"))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModuleConfigInfo {
    pub module_lower: String,
    pub explicit_merges: Vec<(String, String)>,
}

fn parse_module_lower(provider: &str) -> Option<String> {
    for line in provider.lines() {
        let trimmed = line.trim();
        let rest = [
            "protected string $moduleNameLower",
            "protected $moduleNameLower",
            "protected string $nameLower",
            "protected $nameLower",
        ]
        .into_iter()
        .find_map(|prefix| trimmed.strip_prefix(prefix));
        let Some(rest) = rest else {
            continue;
        };
        let Some(eq) = rest.find('=') else {
            continue;
        };
        let value = rest[eq + 1..].trim().trim_end_matches(';').trim();
        let quote = value.as_bytes().first().copied();
        if matches!(quote, Some(b'\'') | Some(b'"')) {
            let q = quote.unwrap() as char;
            if let Some(inner) = value.strip_prefix(q).and_then(|s| s.strip_suffix(q))
                && !inner.is_empty()
            {
                return Some(inner.to_owned());
            }
        }
    }
    None
}

fn parse_module_alias(project: &Project, module: &str) -> Option<String> {
    let path = format!("{DEFAULT_ROOT}/{module}/module.json");
    let text = project.read_file(&path).ok()?;
    let json: serde_json::Value = serde_json::from_str(&text).ok()?;
    let alias = json.get("alias")?.as_str()?.trim();
    (!alias.is_empty()).then(|| alias.to_owned())
}

fn stem_from_merge_arg(tokens: &[crate::php::Token]) -> Option<String> {
    for tok in tokens {
        let crate::php::Kind::Str { value, .. } = &tok.kind else {
            continue;
        };
        let norm = value.replace('\\', "/");
        let lower = norm.to_ascii_lowercase();
        if let Some(pos) = lower.rfind("config/")
            && let Some(stem) = norm[pos + "config/".len()..].strip_suffix(".php")
            && !stem.is_empty()
        {
            return Some(stem.to_owned());
        }
        if let Some(stem) = norm.rsplit('/').next().and_then(|f| f.strip_suffix(".php"))
            && !stem.is_empty()
        {
            return Some(stem.to_owned());
        }
    }
    None
}

fn key_from_merge_arg(tokens: &[crate::php::Token], module_lower: &str) -> Option<String> {
    use crate::php::Kind;
    let mut out = String::new();
    let mut i = 0;
    while i < tokens.len() {
        match &tokens[i].kind {
            Kind::Str { value, .. } => {
                out.push_str(value);
                i += 1;
            }
            Kind::Var(v) if v == "this" => {
                if tokens.get(i + 1).is_some_and(|t| t.kind == Kind::ObjectOp)
                    && let Some(Kind::Ident(prop)) = tokens.get(i + 2).map(|t| &t.kind)
                    && (prop == "moduleNameLower" || prop == "nameLower")
                {
                    out.push_str(module_lower);
                    i += 3;
                } else {
                    return None;
                }
            }
            Kind::Dot => {
                i += 1;
            }
            _ => return None,
        }
    }
    let trimmed = out.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn parse_merge_config_calls(provider: &str, module_lower: &str) -> Vec<(String, String)> {
    use crate::php::{Kind, tokenize};
    if !provider.contains("mergeConfigFrom") {
        return Vec::new();
    }
    let tokens = tokenize(provider, 0, provider.len());
    let mut out = Vec::new();
    let mut i = 0;
    while i + 1 < tokens.len() {
        let is_merge = matches!(&tokens[i].kind, Kind::Ident(n) if n.eq_ignore_ascii_case("mergeConfigFrom"))
            && tokens[i + 1].kind == Kind::Open('(');
        if !is_merge {
            i += 1;
            continue;
        }
        let open = i + 1;
        let mut depth = 0usize;
        let mut close = tokens.len();
        let mut comma = None;
        for (k, tok) in tokens.iter().enumerate().skip(open) {
            match tok.kind {
                Kind::Open(_) => depth += 1,
                Kind::Close(_) => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        close = k;
                        break;
                    }
                }
                Kind::Comma if depth == 1 && comma.is_none() => {
                    comma = Some(k);
                }
                _ => {}
            }
        }
        if let Some(comma_idx) = comma
            && close > comma_idx
        {
            let arg0 = &tokens[open + 1..comma_idx];
            let arg1 = &tokens[comma_idx + 1..close];
            if let (Some(stem), Some(key)) = (
                stem_from_merge_arg(arg0),
                key_from_merge_arg(arg1, module_lower),
            ) {
                out.push((stem.to_ascii_lowercase(), key));
            }
        }
        i = close.saturating_add(1);
    }
    out
}

pub fn config_info(project: &Project, module: &str) -> ModuleConfigInfo {
    let provider_paths = [
        format!("{DEFAULT_ROOT}/{module}/Providers/{module}ServiceProvider.php"),
        format!("{DEFAULT_ROOT}/{module}/app/Providers/{module}ServiceProvider.php"),
    ];
    let mut providers = Vec::new();
    let mut module_lower = None;
    for path in provider_paths {
        if let Ok(text) = project.read_file(&path) {
            if module_lower.is_none() {
                module_lower = parse_module_lower(&text);
            }
            providers.push(text);
        }
    }
    let module_lower = module_lower
        .or_else(|| parse_module_alias(project, module))
        .unwrap_or_else(|| module.to_ascii_lowercase());
    let mut explicit_merges = Vec::new();
    for text in &providers {
        explicit_merges.extend(parse_merge_config_calls(text, &module_lower));
    }
    ModuleConfigInfo {
        module_lower,
        explicit_merges,
    }
}

pub fn config_prefixes_with(info: &ModuleConfigInfo, module: &str, stem: &str) -> Vec<String> {
    let stem_lower = stem.to_ascii_lowercase();
    let mut explicit = Vec::new();
    for (s, key) in &info.explicit_merges {
        if *s == stem_lower && !explicit.contains(key) {
            explicit.push(key.clone());
        }
    }
    if !explicit.is_empty() {
        return explicit;
    }
    if stem_lower == "config" {
        let mut out = vec![info.module_lower.clone()];
        let fallback = module.to_ascii_lowercase();
        if fallback != info.module_lower {
            out.push(fallback);
        }
        return out;
    }
    let dotted = stem.replace('/', ".");
    let mut out = vec![dotted.clone()];
    let prefixed = format!("{}.{dotted}", info.module_lower);
    if dotted != info.module_lower && !dotted.starts_with(&format!("{}.", info.module_lower)) {
        out.push(prefixed);
    }
    out
}

pub fn config_prefixes(project: &Project, rel_path: &str) -> Vec<String> {
    if let Some((module, stem)) = crate::keyrefs::module_config_parts(rel_path) {
        let info = config_info(project, module);
        return config_prefixes_with(&info, module, stem);
    }
    crate::keyrefs::config_file(rel_path).into_iter().collect()
}

pub fn is_scanned_path(rel_path: &str) -> bool {
    let rel_path = rel_path.replace('\\', "/");
    let Some(rest) = rel_path.strip_prefix(&format!("{DEFAULT_ROOT}/")) else {
        return false;
    };
    let Some((_, inner)) = rest.split_once('/') else {
        return false;
    };
    rel_path.ends_with(".php")
        && !rel_path.ends_with(".blade.php")
        && !inner.starts_with("Tests/")
        && !inner.starts_with("tests/")
        && !inner.starts_with("Database/Migrations/")
        && !inner.starts_with("Database/migrations/")
        && !inner.starts_with("database/migrations/")
        && !inner.starts_with("Config/")
        && !inner.starts_with("config/")
        && !inner.starts_with("Resources/")
        && !inner.starts_with("resources/")
}

#[cfg(test)]
mod tests {
    use super::*;
    use openidea_plugin::mock::MockHost;

    fn test_project() -> (MockHost, Project) {
        let host = MockHost::install();
        host.add_file("artisan", "#!/usr/bin/env php\n");
        let project = crate::project::project_of("/project/artisan").unwrap();
        (host, project)
    }

    #[test]
    fn discovers_only_enabled_modules_from_statuses() {
        let (host, project) = test_project();
        host.add_file(
            "composer.json",
            r#"{"require":{"nwidart/laravel-modules":"^10.0"}}"#,
        );
        host.add_file(
            "modules_statuses.json",
            r#"{"Billing": true, "Legacy": false, "Order": true}"#,
        );
        let names: Vec<String> = enabled_names(&project, "/project").into_iter().collect();
        assert_eq!(names, ["Billing", "Order"]);
    }

    #[test]
    fn falls_back_to_module_json_when_statuses_absent() {
        let (host, project) = test_project();
        host.add_file(
            "composer.json",
            r#"{"require":{"nwidart/laravel-modules":"^10.0"}}"#,
        );
        host.add_file("Modules/Billing/module.json", r#"{"name":"Billing"}"#);
        let names: Vec<String> = enabled_names(&project, "/project").into_iter().collect();
        assert_eq!(names, ["Billing"]);
    }

    #[test]
    fn filters_scanned_module_php_paths() {
        assert!(is_scanned_path(
            "Modules/Billing/Services/InvoiceService.php"
        ));
        assert!(is_scanned_path(
            "Modules/Billing/Http/Controllers/InvoiceController.php"
        ));
        assert!(!is_scanned_path(
            "Modules/Billing/Resources/views/index.blade.php"
        ));
        assert!(!is_scanned_path(
            "Modules/Billing/Tests/Feature/InvoiceTest.php"
        ));
        assert!(!is_scanned_path(
            "Modules/Billing/Database/Migrations/2026_01_01_create_invoices.php"
        ));
        assert!(!is_scanned_path("Modules/Billing/Config/config.php"));
    }

    #[test]
    fn discovers_enabled_modules_with_provider_namespace() {
        let (host, project) = test_project();
        host.add_file(
            "composer.json",
            r#"{"require":{"laravel/framework":"^11.0","nwidart/laravel-modules":"^10.0"}}"#,
        );
        host.add_file(
            "modules_statuses.json",
            r#"{"Billing":true,"Legacy":false}"#,
        );
        host.add_file(
            "Modules/Billing/Providers/RouteServiceProvider.php",
            "<?php\nnamespace Modules\\Billing\\Providers;\nclass RouteServiceProvider {\n    protected $moduleNamespace = 'Modules\\Billing\\Http\\Controllers';\n}\n",
        );
        host.add_file(
            "Modules/Legacy/Providers/RouteServiceProvider.php",
            "<?php\nnamespace Modules\\Legacy\\Providers;\nclass RouteServiceProvider {\n    protected $moduleNamespace = 'Modules\\Legacy\\Http\\Controllers';\n}\n",
        );
        let found = discover(&project, "/project");
        assert_eq!(
            found,
            [Module {
                name: "Billing".into(),
                root: "Modules/Billing".into(),
                namespace: "Modules\\Billing\\Http\\Controllers".into(),
            }]
        );
    }

    #[test]
    fn missing_statuses_with_nwidart_enables_all_module_dirs() {
        let (host, project) = test_project();
        host.add_file(
            "composer.json",
            r#"{"require":{"nwidart/laravel-modules":"^10.0"}}"#,
        );
        host.add_file("Modules/Shop/module.json", "{}\n");
        host.add_file("Modules/Order/module.json", "{}\n");
        let names: Vec<_> = discover(&project, "/project")
            .into_iter()
            .map(|m| m.name)
            .collect();
        assert_eq!(names, ["Order", "Shop"]);
    }

    #[test]
    fn route_and_controller_paths_resolve_without_discover() {
        assert_eq!(
            controller_route_source("Modules/Billing/Http/Controllers/InvoiceController.php"),
            Some((
                "Modules/Billing".into(),
                "Modules\\Billing\\Http\\Controllers".into()
            ))
        );
        assert_eq!(
            route_file_source("Modules/Billing/Routes/api.php"),
            Some((
                "Modules/Billing".into(),
                "Modules\\Billing\\Http\\Controllers".into()
            ))
        );
        assert!(is_route_or_controller_path(
            "Modules/Billing/Routes/web.php"
        ));
        assert!(!is_route_or_controller_path(
            "Modules/Billing/Services/InvoiceService.php"
        ));
        assert!(is_module_path(
            "Modules/Billing/Services/InvoiceService.php"
        ));
        assert!(!is_module_path("routes/api.php"));
    }

    #[test]
    fn without_nwidart_discovers_nothing() {
        let (host, project) = test_project();
        host.add_file(
            "composer.json",
            r#"{"require":{"laravel/framework":"^11.0"}}"#,
        );
        host.add_file("Modules/Shop/module.json", "{}\n");
        assert!(discover(&project, "/project").is_empty());
    }

    #[test]
    fn parses_module_namespace_or_falls_back() {
        let text = "<?php\nprotected $moduleNamespace = 'Modules\\Shop\\Http\\Controllers';\n";
        assert_eq!(
            parse_module_namespace(text, "Shop"),
            "Modules\\Shop\\Http\\Controllers"
        );
        assert_eq!(
            parse_module_namespace("<?php\nclass X {}\n", "Shop"),
            "Modules\\Shop\\Http\\Controllers"
        );
    }
}
