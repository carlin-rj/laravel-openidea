use crate::php::{Kind, Token, tokenize};
use crate::project::{find, rel};
use openidea_plugin::Project;
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};

const STATUSES: &str = "modules_statuses.json";
const SETTINGS: &str = "config/modules.php";
const DEFAULT_ROOT: &str = "Modules";
const PACKAGE: &str = "nwidart/laravel-modules";

const VIEWS: [&str; 2] = ["Resources/views/", "resources/views/"];
const LANG: [&str; 3] = ["Resources/lang/", "resources/lang/", "lang/"];

thread_local! {
    static ROOTS: RefCell<BTreeSet<String>> =
        RefCell::new(BTreeSet::from([DEFAULT_ROOT.to_owned()]));
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Module {
    pub name: String,
    pub root: String,
    pub namespace: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Place<'a> {
    pub root: &'a str,
    pub name: &'a str,
    pub inner: &'a str,
}

pub fn place(rel_path: &str) -> Option<Place<'_>> {
    ROOTS.with_borrow(|roots| {
        roots.iter().find_map(|root| {
            let rest = rel_path.strip_prefix(root.as_str())?.strip_prefix('/')?;
            let (name, inner) = rest.split_once('/')?;
            (!name.is_empty()).then(|| Place {
                root: &rel_path[..root.len() + 1 + name.len()],
                name,
                inner,
            })
        })
    })
}

fn kind_path(rel_path: &str) -> Option<String> {
    let inner = place(rel_path)?.inner.to_ascii_lowercase();
    Some(match inner.strip_prefix("app/") {
        Some(rest) => rest.to_owned(),
        None => inner,
    })
}

pub fn holds(rel_path: &str, dirs: &[&str]) -> bool {
    kind_path(rel_path).is_some_and(|inner| dirs.iter().any(|dir| inner.starts_with(dir)))
}

pub fn is_module_path(rel_path: &str) -> bool {
    place(rel_path).is_some()
}

pub fn is_route_file(rel_path: &str) -> bool {
    rel_path.starts_with("routes/") || holds(rel_path, &["routes/"])
}

pub fn is_controller(rel_path: &str) -> bool {
    holds(rel_path, &["http/controllers/"])
}

pub fn is_scanned_path(rel_path: &str) -> bool {
    rel_path.ends_with(".php")
        && !rel_path.ends_with(".blade.php")
        && kind_path(rel_path).is_some_and(|inner| {
            ![
                "tests/",
                "database/migrations/",
                "config/",
                "resources/",
                "lang/",
                "vendor/",
                "node_modules/",
            ]
            .iter()
            .any(|dir| inner.starts_with(dir))
        })
}

fn tail<'a>(rel_path: &'a str, dirs: &[&str]) -> Option<(&'a str, &'a str)> {
    let place = place(rel_path)?;
    let rest = dirs.iter().find_map(|dir| place.inner.strip_prefix(dir))?;
    Some((place.name, rest))
}

pub fn config_name(rel_path: &str) -> Option<String> {
    let classic = tail(rel_path, &["Config/"]);
    let (name, file) = classic.or_else(|| tail(rel_path, &["config/"]))?;
    let stem = file.strip_suffix(".php").filter(|s| !s.is_empty())?;
    let name = name.to_ascii_lowercase();
    if stem == "config" {
        return Some(name);
    }
    let stem = stem.replace('/', ".");
    if classic.is_some() || stem == name || stem.starts_with(&format!("{name}.")) {
        return Some(stem);
    }
    Some(format!("{name}.{stem}"))
}

pub fn view_name(rel_path: &str) -> Option<String> {
    let (name, file) = tail(rel_path, &VIEWS)?;
    let stem = file
        .strip_suffix(".blade.php")
        .or_else(|| file.strip_suffix(".php"))?;
    Some(format!(
        "{}::{}",
        name.to_ascii_lowercase(),
        stem.replace('/', ".")
    ))
}

pub fn lang_file(rel_path: &str) -> Option<(String, &str)> {
    let (name, file) = tail(rel_path, &LANG)?;
    Some((name.to_ascii_lowercase(), file))
}

fn quoted_after<'a>(tokens: &'a [Token], key: &str) -> Option<&'a str> {
    let at = tokens.windows(2).position(|w| {
        matches!(&w[0].kind, Kind::Str { value, .. } if value == key)
            && w[1].kind == Kind::DoubleArrow
    })?;
    tokens[at + 2..]
        .iter()
        .take_while(|t| t.kind != Kind::Comma)
        .find_map(|t| match &t.kind {
            Kind::Str { value, .. } => Some(value.as_str()),
            _ => None,
        })
}

fn configured_root(text: &str) -> Option<String> {
    let tokens = tokenize(text, 0, text.len());
    let paths = tokens
        .iter()
        .position(|t| matches!(&t.kind, Kind::Str { value, .. } if value == "paths"))?;
    let dir = quoted_after(&tokens[paths..], "modules")?.trim_matches('/');
    (!dir.is_empty() && !dir.contains("..")).then(|| dir.to_owned())
}

pub fn modules_dir(project: &Project) -> String {
    let dir = project
        .read_file(SETTINGS)
        .ok()
        .and_then(|text| configured_root(&text))
        .unwrap_or_else(|| DEFAULT_ROOT.to_owned());
    ROOTS.with_borrow_mut(|roots| roots.insert(dir.clone()));
    dir
}

fn installed(project: &Project) -> bool {
    project
        .read_file("composer.json")
        .is_ok_and(|c| c.contains(PACKAGE))
        || project.exists(STATUSES).unwrap_or(false)
}

fn statuses(project: &Project) -> Option<BTreeMap<String, bool>> {
    let text = project.read_file(STATUSES).ok()?;
    let json: serde_json::Value = serde_json::from_str(&text).ok()?;
    Some(
        json.as_object()?
            .iter()
            .map(|(name, on)| (name.clone(), on.as_bool().unwrap_or(false)))
            .collect(),
    )
}

fn enabled(project: &Project, root: &str) -> (String, BTreeSet<String>) {
    if !installed(project) {
        return (DEFAULT_ROOT.to_owned(), BTreeSet::new());
    }
    let dir = modules_dir(project);
    let names = match statuses(project) {
        Some(status) => status
            .into_iter()
            .filter(|(_, on)| *on)
            .map(|(name, _)| name)
            .collect(),
        None => find(project, root, &format!("{dir}/*/module.json"), 500)
            .iter()
            .filter_map(|path| {
                let own = rel(root, path).replace('\\', "/");
                place(&own).map(|p| p.name.to_owned())
            })
            .collect(),
    };
    (dir, names)
}

pub fn enabled_roots(project: &Project, root: &str) -> Vec<String> {
    let (dir, names) = enabled(project, root);
    names
        .into_iter()
        .map(|name| format!("{dir}/{name}/"))
        .collect()
}

pub fn fallback_namespace(module: &str) -> String {
    format!("Modules\\{module}\\Http\\Controllers")
}

pub fn parse_module_namespace(provider: &str, module: &str) -> String {
    let tokens = tokenize(provider, 0, provider.len());
    tokens
        .windows(3)
        .find_map(|w| match (&w[0].kind, &w[1].kind, &w[2].kind) {
            (Kind::Var(name), Kind::Assign, Kind::Str { value, .. })
                if name == "moduleNamespace" && !value.is_empty() =>
            {
                Some(value.replace("\\\\", "\\"))
            }
            _ => None,
        })
        .unwrap_or_else(|| fallback_namespace(module))
}

pub fn discover(project: &Project, root: &str) -> Vec<Module> {
    let (dir, names) = enabled(project, root);
    names
        .into_iter()
        .map(|name| {
            let module_root = format!("{dir}/{name}");
            let namespace = ["Providers", "app/Providers"]
                .iter()
                .find_map(|providers| {
                    project
                        .read_file(&format!(
                            "{module_root}/{providers}/RouteServiceProvider.php"
                        ))
                        .ok()
                })
                .map_or_else(
                    || fallback_namespace(&name),
                    |text| parse_module_namespace(&text, &name),
                );
            Module {
                name,
                root: module_root,
                namespace,
            }
        })
        .collect()
}

fn spellings(suffix: &str) -> Vec<String> {
    let (first, rest) = suffix.split_once('/').unwrap_or((suffix, ""));
    let mut out = vec![suffix.to_owned()];
    match first {
        "**" => {}
        "Routes" | "Config" | "Tests" => {
            out.push(format!("{}/{rest}", first.to_ascii_lowercase()));
        }
        "Resources" => {
            out.push(format!("resources/{rest}"));
            if rest.starts_with("lang/") {
                out.push(rest.to_owned());
            }
        }
        "Database" => {
            let (kind, files) = rest.split_once('/').unwrap_or((rest, ""));
            let kind = kind.to_ascii_lowercase();
            out.push(format!("Database/{kind}/{files}"));
            out.push(format!("database/{kind}/{files}"));
        }
        _ => out.push(format!("app/{suffix}")),
    }
    out
}

pub fn find_in_enabled(project: &Project, root: &str, suffix: &str, limit: u32) -> Vec<String> {
    let (dir, names) = enabled(project, root);
    if names.is_empty() {
        return Vec::new();
    }
    let mut out: Vec<String> = spellings(suffix)
        .iter()
        .flat_map(|suffix| {
            let glob = if suffix.starts_with("**") {
                format!("{dir}/{suffix}")
            } else {
                format!("{dir}/*/{suffix}")
            };
            find(project, root, &glob, limit)
        })
        .filter(|path| {
            let own = rel(root, path).replace('\\', "/");
            place(&own).is_some_and(|p| names.contains(p.name))
        })
        .collect();
    out.sort();
    out.dedup();
    out
}

pub fn psr4(project: &Project, root: &str) -> Vec<(String, String)> {
    let composer = project.read_file("composer.json").unwrap_or_default();
    let mut map = crate::casts::psr4(&composer);
    if !map.iter().any(|(ns, _)| ns == "App\\") {
        map.push(("App\\".to_owned(), "app/".to_owned()));
    }
    let (dir, names) = enabled(project, root);
    for name in &names {
        let base = format!("{dir}/{name}/");
        let Ok(own) = project.read_file(&format!("{base}composer.json")) else {
            continue;
        };
        for (namespace, folder) in crate::casts::psr4(&own) {
            if namespace != "App\\" {
                map.push((namespace, format!("{base}{folder}")));
            }
        }
    }
    if installed(project) && !map.iter().any(|(ns, _)| ns == "Modules\\") {
        map.push(("Modules\\".to_owned(), format!("{dir}/")));
    }
    map.sort_by_key(|(ns, _)| std::cmp::Reverse(ns.len()));
    map.dedup();
    map
}

pub fn changes_modules(rel_path: &str) -> bool {
    matches!(rel_path, "composer.json" | STATUSES | SETTINGS)
        || place(rel_path).is_some_and(|p| matches!(p.inner, "module.json" | "composer.json"))
}

pub fn config_file_parts(rel_path: &str) -> Option<(Place<'_>, bool, &str)> {
    let place = place(rel_path)?;
    let (classic, file) = if let Some(rest) = place.inner.strip_prefix("Config/") {
        (true, rest)
    } else {
        (false, place.inner.strip_prefix("config/")?)
    };
    let stem = file.strip_suffix(".php")?;
    (!stem.is_empty()).then_some((place, classic, stem))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModuleConfigInfo {
    pub module_lower: String,
    pub explicit_merges: Vec<(String, String)>,
}

fn parse_module_lower(provider: &str) -> Option<String> {
    let tokens = tokenize(provider, 0, provider.len());
    tokens
        .windows(3)
        .find_map(|w| match (&w[0].kind, &w[1].kind, &w[2].kind) {
            (Kind::Var(name), Kind::Assign, Kind::Str { value, .. })
                if matches!(name.as_str(), "moduleNameLower" | "nameLower")
                    && !value.is_empty()
                    && !value.contains('$') =>
            {
                Some(value.clone())
            }
            _ => None,
        })
}

fn parse_module_alias(project: &Project, module_root: &str) -> Option<String> {
    let path = format!("{module_root}/module.json");
    let text = project.read_file(&path).ok()?;
    let json: serde_json::Value = serde_json::from_str(&text).ok()?;
    let alias = json.get("alias")?.as_str()?.trim();
    (!alias.is_empty()).then(|| alias.to_owned())
}

fn stem_from_merge_arg(tokens: &[Token]) -> Option<String> {
    for tok in tokens {
        let Kind::Str { value, .. } = &tok.kind else {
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

fn replace_bare_prop(input: &str, needle: &str, replacement: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(pos) = rest.find(needle) {
        out.push_str(&rest[..pos]);
        let after = &rest[pos + needle.len()..];
        let boundary = !after
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_alphanumeric() || b == b'_');
        if boundary {
            out.push_str(replacement);
        } else {
            out.push_str(needle);
        }
        rest = after;
    }
    out.push_str(rest);
    out
}

fn expand_merge_literal(
    provider: &str,
    tok: &Token,
    value: &str,
    module_lower: &str,
) -> Option<String> {
    if !value.contains('$') {
        return Some(value.to_owned());
    }
    if provider.as_bytes().get(tok.start) != Some(&b'"') {
        return None;
    }
    let mut expanded = value
        .replace("{$this->moduleNameLower}", module_lower)
        .replace("{$this->nameLower}", module_lower)
        .replace("${this->moduleNameLower}", module_lower)
        .replace("${this->nameLower}", module_lower);
    expanded = replace_bare_prop(&expanded, "$this->moduleNameLower", module_lower);
    expanded = replace_bare_prop(&expanded, "$this->nameLower", module_lower);
    (!expanded.contains(['$', '{', '}'])).then_some(expanded)
}

fn key_from_merge_arg(provider: &str, tokens: &[Token], module_lower: &str) -> Option<String> {
    let mut out = String::new();
    let mut i = 0;
    while i < tokens.len() {
        match &tokens[i].kind {
            Kind::Str { value, .. } => {
                out.push_str(&expand_merge_literal(
                    provider,
                    &tokens[i],
                    value,
                    module_lower,
                )?);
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
    (!trimmed.is_empty() && !trimmed.contains(['$', '{', '}'])).then(|| trimmed.to_owned())
}

fn parse_merge_config_calls(provider: &str, module_lower: &str) -> Vec<(String, String)> {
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
                key_from_merge_arg(provider, arg1, module_lower),
            ) {
                out.push((stem.to_ascii_lowercase(), key));
            }
        }
        i = close.saturating_add(1);
    }
    out
}

pub fn config_info(project: &Project, module_root: &str, module_name: &str) -> ModuleConfigInfo {
    let provider_paths = [
        format!("{module_root}/Providers/{module_name}ServiceProvider.php"),
        format!("{module_root}/app/Providers/{module_name}ServiceProvider.php"),
    ];
    let mut providers = Vec::new();
    let mut module_lower = None;
    for path in provider_paths {
        if let Ok(text) = project.read_file(&path) {
            if module_lower.is_none() {
                module_lower = parse_module_lower(&text);
            }
            providers.push(text);
            break;
        }
    }
    let module_lower = module_lower
        .or_else(|| parse_module_alias(project, module_root))
        .unwrap_or_else(|| module_name.to_ascii_lowercase());
    let mut explicit_merges = Vec::new();
    for text in &providers {
        explicit_merges.extend(parse_merge_config_calls(text, &module_lower));
    }
    ModuleConfigInfo {
        module_lower,
        explicit_merges,
    }
}

pub fn config_prefixes_with(info: &ModuleConfigInfo, classic: bool, stem: &str) -> Vec<String> {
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
        return vec![info.module_lower.clone()];
    }
    let dotted = stem.replace('/', ".");
    if classic
        || dotted == info.module_lower
        || dotted.starts_with(&format!("{}.", info.module_lower))
    {
        return vec![dotted];
    }
    vec![format!("{}.{dotted}", info.module_lower)]
}

pub fn config_prefixes(project: &Project, rel_path: &str) -> Vec<String> {
    if let Some((place, classic, stem)) = config_file_parts(rel_path) {
        let info = config_info(project, place.root, place.name);
        return config_prefixes_with(&info, classic, stem);
    }
    crate::keyrefs::config_file(rel_path).into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use openidea_plugin::mock::MockHost;

    const COMPOSER: &str =
        r#"{"require":{"nwidart/laravel-modules":"^11.0"},"autoload":{"psr-4":{"App\\":"app/"}}}"#;

    fn project() -> Project {
        openidea_plugin::host::projects().unwrap().remove(0)
    }

    fn names(project: &Project) -> Vec<String> {
        discover(project, "/project")
            .into_iter()
            .map(|m| m.name)
            .collect()
    }

    #[test]
    fn discovers_enabled_modules_with_their_controller_namespace() {
        let host = MockHost::install();
        host.add_file("composer.json", COMPOSER);
        host.add_file(
            "modules_statuses.json",
            r#"{"Billing": true, "Legacy": false, "Shop": true}"#,
        );
        host.add_file(
            "Modules/Billing/Providers/RouteServiceProvider.php",
            "<?php\nclass RouteServiceProvider {\n    protected string $moduleNamespace = 'Modules\\Billing\\Http\\Web';\n}\n",
        );
        let found = discover(&project(), "/project");
        assert_eq!(
            found,
            [
                Module {
                    name: "Billing".into(),
                    root: "Modules/Billing".into(),
                    namespace: "Modules\\Billing\\Http\\Web".into(),
                },
                Module {
                    name: "Shop".into(),
                    root: "Modules/Shop".into(),
                    namespace: "Modules\\Shop\\Http\\Controllers".into(),
                },
            ]
        );
    }

    #[test]
    fn module_json_enables_modules_without_statuses() {
        let host = MockHost::install();
        host.add_file("composer.json", COMPOSER);
        host.add_file("Modules/Shop/module.json", "{}\n");
        host.add_file("Modules/Order/module.json", "{}\n");
        assert_eq!(names(&project()), ["Order", "Shop"]);
    }

    #[test]
    fn projects_without_the_package_have_no_modules() {
        let host = MockHost::install();
        host.add_file(
            "composer.json",
            r#"{"require":{"laravel/framework":"^11.0"}}"#,
        );
        host.add_file("Modules/Shop/module.json", "{}\n");
        assert!(names(&project()).is_empty());
    }

    #[test]
    fn follows_the_modules_folder_of_the_config() {
        let host = MockHost::install();
        host.add_file("composer.json", COMPOSER);
        host.add_file(
            "config/modules.php",
            "<?php\nreturn [\n    'stubs' => ['modules' => 'no'],\n    'paths' => [\n        'modules' => base_path('src/Domains'),\n        'assets' => public_path('modules'),\n    ],\n];\n",
        );
        host.add_file("modules_statuses.json", r#"{"Billing": true}"#);
        host.add_file("src/Domains/Billing/routes/web.php", "<?php\n");
        let project = project();
        assert_eq!(
            find_in_enabled(&project, "/project", "Routes/**/*.php", 10),
            ["/project/src/Domains/Billing/routes/web.php"]
        );
        assert!(is_route_file("src/Domains/Billing/routes/web.php"));
    }

    #[test]
    fn reads_the_classic_and_the_app_layout() {
        for controller in [
            "Modules/Billing/Http/Controllers/InvoiceController.php",
            "Modules/Billing/app/Http/Controllers/InvoiceController.php",
        ] {
            assert!(is_controller(controller) && is_scanned_path(controller));
        }
        for route in [
            "routes/api.php",
            "Modules/Billing/Routes/api.php",
            "Modules/Billing/routes/api.php",
        ] {
            assert!(is_route_file(route));
        }
        for skipped in [
            "Modules/Billing/Resources/views/index.blade.php",
            "Modules/Billing/Tests/Feature/InvoiceTest.php",
            "Modules/Billing/database/migrations/2026_01_01_create_invoices.php",
            "Modules/Billing/Config/config.php",
        ] {
            assert!(!is_scanned_path(skipped));
        }
    }

    #[test]
    fn names_module_config_views_and_translations() {
        let config = |p: &str| config_name(p).unwrap();
        assert_eq!(config("Modules/Billing/Config/config.php"), "billing");
        assert_eq!(config("Modules/Billing/Config/taxes.php"), "taxes");
        assert_eq!(config("Modules/Billing/config/config.php"), "billing");
        assert_eq!(config("Modules/Billing/config/taxes.php"), "billing.taxes");
        assert_eq!(
            view_name("Modules/Billing/resources/views/invoices/show.blade.php").unwrap(),
            "billing::invoices.show"
        );
        assert_eq!(
            lang_file("Modules/Billing/lang/en/messages.php").unwrap(),
            ("billing".to_owned(), "en/messages.php")
        );
    }

    #[test]
    fn maps_namespaces_from_the_composer_files_of_the_modules() {
        let host = MockHost::install();
        host.add_file("composer.json", COMPOSER);
        host.add_file(
            "modules_statuses.json",
            r#"{"Billing": true, "Shop": true}"#,
        );
        host.add_file(
            "Modules/Billing/composer.json",
            r#"{"autoload":{"psr-4":{"Modules\\Billing\\":"app/"}}}"#,
        );
        let map = psr4(&project(), "/project");
        let has = |ns: &str, dir: &str| map.contains(&(ns.to_owned(), dir.to_owned()));
        assert!(has("Modules\\Billing\\", "Modules/Billing/app/"));
        assert!(has("Modules\\", "Modules/"));
        assert_eq!(map[0].0, "Modules\\Billing\\");
    }

    #[test]
    fn parses_module_lower_with_comments_visibility_and_whitespace() {
        assert_eq!(
            parse_module_lower(
                "<?php\nclass P { protected string $nameLower = 'fatura'; // alias\n}"
            )
            .as_deref(),
            Some("fatura")
        );
        assert_eq!(
            parse_module_lower("<?php\nclass P {\n    public   $moduleNameLower\n        =\n        \"work_order\";\n}").as_deref(),
            Some("work_order")
        );
        assert_eq!(
            parse_module_lower("<?php\nclass P { protected string $nameLower = \"{$prefix}\"; }"),
            None
        );
    }

    #[test]
    fn resolves_merge_config_interpolation_and_preserves_layout_prefixes() {
        let host = MockHost::install();
        host.add_file("composer.json", COMPOSER);
        host.add_file("modules_statuses.json", r#"{"Billing":true}"#);
        host.add_file(
            "Modules/Billing/Providers/BillingServiceProvider.php",
            concat!(
                "<?php\n",
                "class BillingServiceProvider {\n",
                "    protected string $nameLower = 'fatura'; // alias\n",
                "    public function register() {\n",
                "        $this->mergeConfigFrom(module_path($this->name, 'config/taxes.php'), \"{$this->nameLower}.taxes\");\n",
                "        $this->mergeConfigFrom(module_path($this->name, 'config/dynamic.php'), \"{$prefix}.dynamic\");\n",
                "        $this->mergeConfigFrom(module_path($this->name, 'config/plain.php'), '{$this->nameLower}.plain');\n",
                "        $this->mergeConfigFrom(module_path($this->name, 'config/concat.php'), $this->nameLower . '.concat');\n",
                "    }\n",
                "}\n",
            ),
        );
        let p = project();
        assert_eq!(
            config_prefixes(&p, "Modules/Billing/config/taxes.php"),
            ["fatura.taxes"]
        );
        assert_eq!(
            config_prefixes(&p, "Modules/Billing/config/dynamic.php"),
            ["fatura.dynamic"]
        );
        assert_eq!(
            config_prefixes(&p, "Modules/Billing/config/plain.php"),
            ["fatura.plain"]
        );
        assert_eq!(
            config_prefixes(&p, "Modules/Billing/config/concat.php"),
            ["fatura.concat"]
        );
        assert_eq!(
            config_prefixes(&p, "Modules/Billing/Config/classic.php"),
            ["classic"]
        );
        assert_eq!(
            config_prefixes(&p, "Modules/Billing/config/app.php"),
            ["fatura.app"]
        );
        assert_eq!(
            config_prefixes(&p, "Modules/Billing/config/config.php"),
            ["fatura"]
        );
    }
}
