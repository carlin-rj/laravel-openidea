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
