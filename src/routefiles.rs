use crate::index::routes::{APP_CONTROLLERS, Source};
use crate::modules::{self, Module};
use crate::php::{Kind, Token, callee_before, tokenize};
use crate::project::{find, is_lumen, rel};
use openidea_plugin::Project;

const BOOTSTRAP: &str = "bootstrap/app.php";

#[derive(Debug, Default)]
pub struct RouteFiles {
    lumen: bool,
    loaded: Vec<(String, Source)>,
    modules: Vec<Module>,
}

impl RouteFiles {
    pub fn load(project: &Project, root: &str) -> Self {
        let lumen = is_lumen(project);
        Self {
            lumen,
            loaded: if lumen {
                loaded_by(&project.read_file(BOOTSTRAP).unwrap_or_default())
            } else {
                Vec::new()
            },
            modules: modules::discover(project, root),
        }
    }

    pub fn holds(&self, rel_path: &str) -> bool {
        rel_path.starts_with("routes/")
            || self.loaded.iter().any(|(path, _)| path == rel_path)
            || modules::is_route_file(rel_path) && self.module_of(rel_path).is_some()
    }

    fn module_of(&self, rel_path: &str) -> Option<&Module> {
        let place = modules::place(rel_path)?;
        self.modules.iter().find(|m| m.root == place.root)
    }

    pub fn source(&self, rel_path: &str) -> Source {
        if let Some((_, source)) = self.loaded.iter().find(|(path, _)| path == rel_path) {
            return source.clone();
        }
        Source {
            namespace: self
                .module_of(rel_path)
                .map_or_else(|| APP_CONTROLLERS.to_owned(), |m| m.namespace.clone()),
            dotted_names: self.lumen,
            ..Source::default()
        }
    }

    pub fn paths(&self, project: &Project, root: &str) -> Vec<String> {
        let mut paths = find(project, root, "routes/**/*.php", 1000);
        paths.extend(modules::find_in_enabled(
            project,
            root,
            "Routes/**/*.php",
            1000,
        ));
        for (path, _) in &self.loaded {
            if !path.starts_with("routes/") && project.exists(path).unwrap_or(false) {
                paths.push(crate::project::join(root, path));
            }
        }
        paths.sort();
        paths.dedup();
        paths
    }

    pub fn paths_for_controller(
        &self,
        project: &Project,
        root: &str,
        rel_path: &str,
    ) -> Vec<String> {
        let module = self.module_of(rel_path);
        self.paths(project, root)
            .into_iter()
            .filter(|path| {
                let own = rel(root, path).replace('\\', "/");
                self.module_of(&own).map(|m| &m.root) == module.map(|m| &m.root)
                    || module.is_some() && !modules::is_module_path(&own)
            })
            .collect()
    }
}

fn normalized(path: &str) -> Option<String> {
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            part => parts.push(part),
        }
    }
    (!parts.is_empty()).then(|| parts.join("/"))
}

fn required(tokens: &[Token], at: usize) -> Option<String> {
    let mut i = at + 1;
    while tokens.get(i).is_some_and(|t| t.kind == Kind::Open('(')) {
        i += 1;
    }
    let Kind::Ident(base) = &tokens.get(i)?.kind else {
        return None;
    };
    let value = tokens[i + 1..]
        .iter()
        .take_while(|t| t.kind != Kind::Semicolon)
        .find_map(|t| match &t.kind {
            Kind::Str { value, .. } => Some(value.as_str()),
            _ => None,
        })?;
    match base.to_ascii_lowercase().trim_start_matches('\\') {
        "__dir__" => normalized(&format!("bootstrap/{value}")),
        "base_path" => normalized(value),
        _ => None,
    }
}

fn group_source(tokens: &[Token], open: usize, outer: &Source) -> Source {
    let mut source = outer.clone();
    let mut depth = 0usize;
    for i in open..tokens.len() {
        match &tokens[i].kind {
            Kind::Open('{') => break,
            Kind::Open(_) => depth += 1,
            Kind::Close(_) => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    break;
                }
            }
            Kind::Str { value: key, .. }
                if depth == 2
                    && tokens
                        .get(i + 1)
                        .is_some_and(|t| t.kind == Kind::DoubleArrow) =>
            {
                if let Some(Kind::Str { value, .. }) = tokens.get(i + 2).map(|t| &t.kind) {
                    source.enter(key, value);
                }
            }
            _ => {}
        }
    }
    source
}

fn loaded_by(bootstrap: &str) -> Vec<(String, Source)> {
    let tokens = tokenize(bootstrap, 0, bootstrap.len());
    let mut groups: Vec<(usize, Source)> = Vec::new();
    let mut pending: Option<Source> = None;
    let mut depth = 0usize;
    let mut out: Vec<(String, Source)> = Vec::new();
    let base = Source {
        dotted_names: true,
        ..Source::default()
    };
    for (i, t) in tokens.iter().enumerate() {
        match &t.kind {
            Kind::Open('(') if callee_before(&tokens, i).is_some_and(|c| c.name == "group") => {
                let outer = groups.last().map_or(&base, |(_, s)| s);
                pending = Some(group_source(&tokens, i, outer));
            }
            Kind::Open('{') => {
                depth += 1;
                if let Some(source) = pending.take() {
                    groups.push((depth, source));
                }
            }
            Kind::Close('}') => {
                if groups.last().is_some_and(|(at, _)| *at == depth) {
                    groups.pop();
                }
                depth = depth.saturating_sub(1);
            }
            Kind::Ident(word)
                if ["require", "require_once", "include", "include_once"]
                    .iter()
                    .any(|w| word.eq_ignore_ascii_case(w)) =>
            {
                let Some(path) = required(&tokens, i) else {
                    continue;
                };
                let grouped = groups.last().map(|(_, s)| s);
                if grouped.is_none() && !path.starts_with("routes/") {
                    continue;
                }
                let source = grouped.unwrap_or(&base).clone();
                if !out.iter().any(|(known, _)| *known == path) {
                    out.push((path, source));
                }
            }
            _ => {}
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_route_files_lumen_loads() {
        let bootstrap = r#"<?php
require_once __DIR__.'/../vendor/autoload.php';
$app = new Laravel\Lumen\Application(dirname(__DIR__));
$app->configure('app');
$app->router->group([
    'namespace' => 'App\Http\Controllers',
], function ($router) {
    require __DIR__.'/../routes/web.php';
});
$app->router->group(['namespace' => 'App\Api', 'prefix' => 'api', 'as' => 'api'], function ($router) {
    $router->group(['prefix' => 'v1', 'as' => 'v1'], function ($router) {
        require base_path('app/Api/routes.php');
    });
});
return $app;
"#;
        assert_eq!(
            loaded_by(bootstrap),
            [
                (
                    "routes/web.php".to_owned(),
                    Source {
                        namespace: "App\\Http\\Controllers".into(),
                        dotted_names: true,
                        ..Source::default()
                    }
                ),
                (
                    "app/Api/routes.php".to_owned(),
                    Source {
                        namespace: "App\\Api".into(),
                        name: "api.v1".into(),
                        uri: "/api/v1".into(),
                        dotted_names: true,
                    }
                ),
            ]
        );
    }
}
