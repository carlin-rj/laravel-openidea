use crate::project::{find, rel};
use openidea_plugin::Project;
use std::collections::BTreeMap;

const STATUSES: &str = "modules_statuses.json";
const DEFAULT_ROOT: &str = "Modules";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Module {
    pub name: String,
    pub root: String,
}

fn has_nwidart(project: &Project) -> bool {
    project
        .read_file("composer.json")
        .is_ok_and(|c| c.contains("nwidart/laravel-modules"))
        || project.exists(STATUSES).unwrap_or(false)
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

/// Discover enabled `nwidart/laravel-modules` modules under `Modules/`.
pub fn discover(project: &Project, root: &str) -> Vec<Module> {
    if !has_nwidart(project) {
        return Vec::new();
    }
    let status = statuses(project);
    let mut names: Vec<String> = Vec::new();
    if let Some(status) = &status {
        names.extend(
            status
                .iter()
                .filter(|(_, enabled)| **enabled)
                .map(|(name, _)| name.clone()),
        );
    } else {
        for path in find(project, root, &format!("{DEFAULT_ROOT}/*/module.json"), 500) {
            let rel_path = rel(root, &path).replace('\\', "/");
            if let Some(name) = rel_path
                .strip_prefix(&format!("{DEFAULT_ROOT}/"))
                .and_then(|rest| rest.split('/').next())
            {
                names.push(name.to_owned());
            }
        }
        if names.is_empty() {
            for path in find(project, root, &format!("{DEFAULT_ROOT}/*"), 500) {
                let rel_path = rel(root, &path).replace('\\', "/");
                if let Some(name) = rel_path.strip_prefix(&format!("{DEFAULT_ROOT}/")) {
                    let name = name.trim_matches('/');
                    if !name.is_empty() && !name.contains('/') {
                        names.push(name.to_owned());
                    }
                }
            }
        }
    }
    names.sort();
    names.dedup();
    names
        .into_iter()
        .filter(|name| !status.as_ref().is_some_and(|s| s.get(name) == Some(&false)))
        .map(|name| {
            let module_root = format!("{DEFAULT_ROOT}/{name}");
            Module {
                name,
                root: module_root,
            }
        })
        .collect()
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

    fn project() -> Project {
        openidea_plugin::host::projects().unwrap().remove(0)
    }

    #[test]
    fn discovers_only_enabled_modules_from_statuses() {
        let host = MockHost::install();
        host.add_file(
            "composer.json",
            r#"{"require":{"nwidart/laravel-modules":"^10.0"}}"#,
        );
        host.add_file(
            "modules_statuses.json",
            r#"{"Billing": true, "Legacy": false, "Order": true}"#,
        );
        let found = discover(&project(), "/project");
        let names: Vec<&str> = found.iter().map(|m| m.name.as_str()).collect();
        assert_eq!(names, ["Billing", "Order"]);
    }

    #[test]
    fn falls_back_to_module_json_when_statuses_absent() {
        let host = MockHost::install();
        host.add_file(
            "composer.json",
            r#"{"require":{"nwidart/laravel-modules":"^10.0"}}"#,
        );
        host.add_file("Modules/Billing/module.json", r#"{"name":"Billing"}"#);
        let found = discover(&project(), "/project");
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].root, "Modules/Billing");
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
}
