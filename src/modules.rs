use crate::project::{find, rel};
use openidea_plugin::Project;
use std::collections::{BTreeMap, BTreeSet};

const STATUSES: &str = "modules_statuses.json";
const DEFAULT_ROOT: &str = "Modules";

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

pub fn module_of_rel(rel_path: &str) -> Option<&str> {
    let rest = rel_path.strip_prefix("Modules/")?;
    let (name, _) = rest.split_once('/')?;
    (!name.is_empty()).then_some(name)
}

/// Find files matching `Modules/*/{suffix}` (or `Modules/{suffix}` when `suffix` starts with `**`)
/// in a single host `find()` call, filtered in memory to enabled modules.
pub fn find_in_enabled(project: &Project, root: &str, suffix: &str, limit: u32) -> Vec<String> {
    let enabled = enabled_names(project, root);
    if enabled.is_empty() {
        return Vec::new();
    }
    let glob = if suffix.starts_with("**") {
        format!("{DEFAULT_ROOT}/{suffix}")
    } else {
        format!("{DEFAULT_ROOT}/*/{suffix}")
    };
    find(project, root, &glob, limit)
        .into_iter()
        .filter(|path| {
            let rel_path = rel(root, path).replace('\\', "/");
            module_of_rel(&rel_path).is_some_and(|name| enabled.contains(name))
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
        let names: Vec<String> = enabled_names(&project(), "/project").into_iter().collect();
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
        let names: Vec<String> = enabled_names(&project(), "/project").into_iter().collect();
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
}
