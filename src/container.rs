use crate::casts;
use crate::eloquent;
use crate::indexer;
use crate::php::{Kind, Token, tokenize};
use crate::project::{self, Lines};
use openidea_plugin::{Location, Project};
use std::collections::{BTreeSet, VecDeque};

const MAX_TYPE_HOPS: usize = 12;

pub fn definition(project: &Project, root: &str, text: &str, cursor: usize) -> Option<Location> {
    let (start, end) = eloquent::word_span(text, cursor)?;
    let method = &text[start..end];
    if !text[end..].trim_start().starts_with('(') {
        return None;
    }
    let arrow_start = arrow_before(text, start)?;
    let raw_class = receiver_class(text, arrow_start)?;
    let fqn = resolve_class_fqn(text, &raw_class)?;

    let project_map = crate::modules::psr4(project, root);
    let mut vendor_map: Option<Vec<(String, String)>> = None;

    let mut queue = VecDeque::new();
    let mut visited = BTreeSet::new();
    queue.push_back(fqn);

    while let Some(cur_fqn) = queue.pop_front() {
        let clean = cur_fqn.trim_start_matches('\\').to_owned();
        if visited.len() >= MAX_TYPE_HOPS || !visited.insert(clean.clone()) {
            continue;
        }
        let Some((rel_path, src)) = read_class_file(project, &project_map, &mut vendor_map, &clean)
        else {
            continue;
        };
        let parsed = parse_type(&src);
        if let Some((m_start, m_end)) = parsed.method_span(method) {
            let lines = Lines::new(&src);
            return Some(Location {
                path: project::join(root, &rel_path),
                range: lines.range(&src, m_start, m_end),
            });
        }
        let (ns, imports) = indexer::imports(&src);
        let ns = if ns.is_empty() {
            clean
                .rsplit_once('\\')
                .map(|(n, _)| n.to_owned())
                .unwrap_or_default()
        } else {
            ns
        };
        for trait_name in parsed.traits {
            queue.push_back(indexer::resolve(&trait_name, &ns, &imports));
        }
        for parent in parsed.parents {
            queue.push_back(indexer::resolve(&parent, &ns, &imports));
        }
    }
    None
}

pub(crate) fn form_request_fields(
    project: &Project,
    root: &str,
    caller_text: &str,
    class_name: &str,
) -> Option<Vec<crate::index::Entry>> {
    let fqn = resolve_class_fqn(caller_text, class_name)?;
    let project_map = crate::modules::psr4(project, root);
    let (rel_path, src) = casts::file_of(project, &project_map, &fqn)?;
    if !is_form_request(project, &project_map, &fqn, &src) {
        return None;
    }
    let (b_start, b_end) = method_body_span(&src, "rules")?;
    let abs_path = project::join(root, &rel_path);
    let lines = Lines::new(&src);
    let tokens = tokenize(&src, b_start, b_end);
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for key in crate::php::array_keys(&tokens) {
        let field = key.path.split('.').next().unwrap_or(&key.path);
        if field.is_empty() || field == "*" || !seen.insert(field.to_owned()) {
            continue;
        }
        out.push(crate::index::Entry::new(
            field.to_owned(),
            Some("validated · FormRequest".to_owned()),
            &abs_path,
            lines.range(&src, key.start, key.end),
        ));
    }
    (!out.is_empty()).then_some(out)
}

fn is_form_request(
    project: &Project,
    project_map: &[(String, String)],
    fqn: &str,
    src: &str,
) -> bool {
    let mut queue = VecDeque::new();
    let mut visited = BTreeSet::new();
    queue.push_back((fqn.to_owned(), src.to_owned()));
    while let Some((cur_fqn, cur_src)) = queue.pop_front() {
        let clean = cur_fqn.trim_start_matches('\\').to_owned();
        if visited.len() >= 4 || !visited.insert(clean.clone()) {
            continue;
        }
        let parsed = parse_type(&cur_src);
        let (ns, imports) = indexer::imports(&cur_src);
        let ns = if ns.is_empty() {
            clean
                .rsplit_once('\\')
                .map(|(n, _)| n.to_owned())
                .unwrap_or_default()
        } else {
            ns
        };
        for parent in parsed.parents {
            let parent_fqn = indexer::resolve(&parent, &ns, &imports);
            let clean_parent = parent_fqn.trim_start_matches('\\');
            if clean_parent.eq_ignore_ascii_case("Illuminate\\Foundation\\Http\\FormRequest") {
                return true;
            }
            if let Some((_, p_src)) = casts::file_of(project, project_map, clean_parent) {
                queue.push_back((clean_parent.to_owned(), p_src));
            } else if clean_parent.rsplit('\\').next().unwrap_or(clean_parent) == "FormRequest" {
                return true;
            }
        }
    }
    false
}

fn method_body_span(text: &str, target: &str) -> Option<(usize, usize)> {
    let tokens = tokenize(text, 0, text.len());
    let at = (0..tokens.len()).find(|&i| {
        ident(&tokens, i).is_some_and(|s| s.eq_ignore_ascii_case("class"))
            && !matches!(
                i.checked_sub(1).map(|k| &tokens[k].kind),
                Some(Kind::DoubleColon)
            )
            && !matches!(
                i.checked_sub(1).map(|k| &tokens[k].kind),
                Some(Kind::Ident(w)) if w.eq_ignore_ascii_case("new")
            )
            && ident(&tokens, i + 1).is_some()
    })?;
    let open = (at + 2..tokens.len()).find(|&k| tokens[k].kind == Kind::Open('{'))?;
    let body_end = matching_close(&tokens, open);
    let mut depth = 0usize;
    let mut j = open;
    while j < body_end {
        match &tokens[j].kind {
            Kind::Open(_) => depth += 1,
            Kind::Close(_) => depth = depth.saturating_sub(1),
            Kind::Ident(f) if depth == 1 && f.eq_ignore_ascii_case("function") => {
                if let Some(name) = ident(&tokens, j + 1) {
                    let mut b = j + 2;
                    while b < body_end
                        && !matches!(tokens[b].kind, Kind::Open('{') | Kind::Semicolon)
                    {
                        if tokens[b].kind == Kind::Open('(') {
                            b = matching_close(&tokens, b);
                        }
                        b += 1;
                    }
                    if tokens.get(b).is_some_and(|t| t.kind == Kind::Open('{')) {
                        let close = matching_close(&tokens, b);
                        if name.eq_ignore_ascii_case(target) {
                            let end = tokens.get(close).map_or(text.len(), |t| t.start);
                            return Some((tokens[b].end, end));
                        }
                        j = close + 1;
                        continue;
                    }
                    j = b + 1;
                    continue;
                }
            }
            _ => {}
        }
        j += 1;
    }
    None
}

fn arrow_before(text: &str, start: usize) -> Option<usize> {
    let trimmed = text[..start].trim_end();
    trimmed
        .strip_suffix("?->")
        .or_else(|| trimmed.strip_suffix("->"))
        .map(str::len)
}

fn receiver_class(text: &str, arrow_start: usize) -> Option<String> {
    let tokens = tokenize(text, 0, arrow_start);
    let last = tokens.len().checked_sub(1)?;
    match &tokens[last].kind {
        Kind::Close(')') => {
            let open = matching_open(&tokens, last)?;
            container_call_class(&tokens, open, last)
        }
        Kind::Var(name) => {
            if last > 0 && matches!(tokens[last - 1].kind, Kind::ObjectOp | Kind::DoubleColon) {
                return None;
            }
            assigned_container_class(&tokens, name)
        }
        _ => None,
    }
}

fn matching_open(tokens: &[Token], close: usize) -> Option<usize> {
    let mut depth = 0usize;
    let mut i = close;
    loop {
        match tokens[i].kind {
            Kind::Close(')') => depth += 1,
            Kind::Open('(') => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
        if i == 0 {
            return None;
        }
        i -= 1;
    }
}

fn matching_close(tokens: &[Token], open: usize) -> usize {
    let mut depth = 0usize;
    for (j, t) in tokens.iter().enumerate().skip(open) {
        match t.kind {
            Kind::Open(_) => depth += 1,
            Kind::Close(_) => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return j;
                }
            }
            _ => {}
        }
    }
    tokens.len()
}

fn ident(tokens: &[Token], i: usize) -> Option<&str> {
    match &tokens.get(i)?.kind {
        Kind::Ident(s) => Some(s),
        _ => None,
    }
}

fn is_container_callee(tokens: &[Token], open: usize) -> bool {
    let Some(name_idx) = open.checked_sub(1) else {
        return false;
    };
    let Some(name) = ident(tokens, name_idx) else {
        return false;
    };
    let short_name = name.trim_start_matches('\\');
    if short_name.eq_ignore_ascii_case("app") || short_name.eq_ignore_ascii_case("resolve") {
        let prev = name_idx.checked_sub(1).map(|k| &tokens[k].kind);
        return !matches!(prev, Some(Kind::ObjectOp | Kind::DoubleColon))
            && !matches!(
                prev,
                Some(Kind::Ident(w)) if w.eq_ignore_ascii_case("function") || w.eq_ignore_ascii_case("new")
            );
    }
    if !(name.eq_ignore_ascii_case("make") || name.eq_ignore_ascii_case("makeWith")) {
        return false;
    }
    let Some(op_idx) = name_idx.checked_sub(1) else {
        return false;
    };
    match &tokens[op_idx].kind {
        Kind::DoubleColon => op_idx
            .checked_sub(1)
            .and_then(|k| ident(tokens, k))
            .is_some_and(|cls| {
                cls.rsplit('\\')
                    .next()
                    .is_some_and(|s| s.eq_ignore_ascii_case("app"))
            }),
        Kind::ObjectOp => {
            let Some(recv_idx) = op_idx.checked_sub(1) else {
                return false;
            };
            match &tokens[recv_idx].kind {
                Kind::Var(v) => v == "app" || v == "container",
                Kind::Ident(prop) => {
                    prop == "app"
                        && recv_idx
                            .checked_sub(1)
                            .is_some_and(|k| tokens[k].kind == Kind::ObjectOp)
                }
                Kind::Close(')') => {
                    let Some(recv_open) = matching_open(tokens, recv_idx) else {
                        return false;
                    };
                    recv_open
                        .checked_sub(1)
                        .and_then(|k| ident(tokens, k))
                        .is_some_and(|callee| {
                            let s = callee.trim_start_matches('\\');
                            s.eq_ignore_ascii_case("app") || s.eq_ignore_ascii_case("getInstance")
                        })
                }
                _ => false,
            }
        }
        _ => false,
    }
}

fn container_call_class(tokens: &[Token], open: usize, close: usize) -> Option<String> {
    if !is_container_callee(tokens, open) {
        return None;
    }
    let mut arg_end = close;
    let mut depth = 0usize;
    for (i, t) in tokens.iter().enumerate().take(close).skip(open + 1) {
        match t.kind {
            Kind::Open(_) => depth += 1,
            Kind::Close(_) => depth = depth.saturating_sub(1),
            Kind::Comma if depth == 0 => {
                arg_end = i;
                break;
            }
            _ => {}
        }
    }
    let arg = &tokens[open + 1..arg_end];
    if arg.len() == 3
        && let Kind::Ident(cls) = &arg[0].kind
        && arg[1].kind == Kind::DoubleColon
        && matches!(&arg[2].kind, Kind::Ident(k) if k.eq_ignore_ascii_case("class"))
    {
        return Some(cls.clone());
    }
    None
}

fn enclosing_function_start(tokens: &[Token]) -> usize {
    let mut depth = 0i32;
    let mut min_depth = 0i32;
    for i in (0..tokens.len()).rev() {
        match &tokens[i].kind {
            Kind::Close('{') => depth += 1,
            Kind::Open('{') => {
                depth -= 1;
                if depth < min_depth {
                    min_depth = depth;
                    if let Some(prev) = i.checked_sub(1)
                        && is_function_header(tokens, prev)
                    {
                        return i + 1;
                    }
                }
            }
            _ => {}
        }
    }
    0
}

fn is_function_header(tokens: &[Token], before_brace: usize) -> bool {
    let mut i = before_brace;
    let mut steps = 0usize;
    while steps < 40 {
        match &tokens[i].kind {
            Kind::Ident(w) if w.eq_ignore_ascii_case("function") => return true,
            Kind::Close(')') => {
                let Some(open) = matching_open(tokens, i) else {
                    return false;
                };
                i = open;
            }
            Kind::Semicolon | Kind::Open('{') | Kind::Close('}') => return false,
            _ => {}
        }
        if i == 0 {
            return false;
        }
        i -= 1;
        steps += 1;
    }
    false
}

fn assigned_container_class(tokens: &[Token], var_name: &str) -> Option<String> {
    let start = enclosing_function_start(tokens);
    let mut found = None;
    let mut i = start;
    while i + 3 < tokens.len() {
        if matches!(&tokens[i].kind, Kind::Var(v) if v == var_name)
            && tokens[i + 1].kind == Kind::Assign
            && !(i > 0 && matches!(tokens[i - 1].kind, Kind::ObjectOp | Kind::DoubleColon))
        {
            found = None;
            let mut j = i + 2;
            while j < tokens.len() && tokens[j].kind != Kind::Semicolon {
                if tokens[j].kind == Kind::Open('(') {
                    let close = matching_close(tokens, j);
                    if close < tokens.len()
                        && tokens
                            .get(close + 1)
                            .is_some_and(|t| t.kind == Kind::Semicolon)
                    {
                        if let Some(cls) = container_call_class(tokens, j, close) {
                            found = Some(cls);
                        }
                        break;
                    }
                }
                j += 1;
            }
        }
        i += 1;
    }
    found
}

fn resolve_class_fqn(text: &str, raw_class: &str) -> Option<String> {
    let (ns, imports) = indexer::imports(text);
    if raw_class.eq_ignore_ascii_case("self") || raw_class.eq_ignore_ascii_case("static") {
        let own = crate::scope_of(text).class?;
        return Some(indexer::resolve(&own, &ns, &imports));
    }
    Some(indexer::resolve(raw_class, &ns, &imports))
}

fn vendor_psr4(project: &Project) -> Vec<(String, String)> {
    let Ok(text) = project.read_file("vendor/composer/autoload_psr4.php") else {
        return Vec::new();
    };
    parse_autoload_psr4(&text)
}

fn parse_autoload_psr4(text: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for line in text.lines() {
        let Some((left, right)) = line.split_once("=>") else {
            continue;
        };
        let Some(ns) = quoted_string(left) else {
            continue;
        };
        let ns = ns.replace("\\\\", "\\");
        if ns.is_empty() {
            continue;
        }
        for (marker, base) in [("$vendorDir . ", "vendor/"), ("$baseDir . ", "")] {
            let mut rest = right;
            while let Some(at) = rest.find(marker) {
                let after = &rest[at + marker.len()..];
                if let Some(path) = quoted_string(after) {
                    let trimmed = path.trim_start_matches('/').trim_end_matches('/');
                    let dir = if trimmed.is_empty() {
                        base.to_owned()
                    } else {
                        format!("{base}{trimmed}/")
                    };
                    out.push((ns.clone(), dir));
                }
                rest = after;
            }
        }
    }
    out.sort_by_key(|a| std::cmp::Reverse(a.0.len()));
    out
}

fn quoted_string(s: &str) -> Option<String> {
    let start = s.find('\'')?;
    let rest = &s[start + 1..];
    let mut out = String::new();
    let mut chars = rest.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => {
                if let Some(next) = chars.next() {
                    if next == '\'' || next == '\\' {
                        out.push(next);
                    } else {
                        out.push('\\');
                        out.push(next);
                    }
                }
            }
            '\'' => return Some(out),
            _ => out.push(c),
        }
    }
    None
}

fn read_class_file(
    project: &Project,
    project_map: &[(String, String)],
    vendor_map: &mut Option<Vec<(String, String)>>,
    fqn: &str,
) -> Option<(String, String)> {
    if let Some(found) = casts::file_of(project, project_map, fqn) {
        return Some(found);
    }
    let map = vendor_map.get_or_insert_with(|| vendor_psr4(project));
    casts::file_of(project, map, fqn)
}

#[derive(Default)]
struct ParsedType {
    parents: Vec<String>,
    traits: Vec<String>,
    methods: Vec<(String, usize, usize)>,
}

impl ParsedType {
    fn method_span(&self, name: &str) -> Option<(usize, usize)> {
        self.methods
            .iter()
            .find(|(m, _, _)| m.eq_ignore_ascii_case(name))
            .map(|(_, s, e)| (*s, *e))
    }
}

fn parse_type(text: &str) -> ParsedType {
    let tokens = tokenize(text, 0, text.len());
    let Some(at) = (0..tokens.len()).find(|&i| {
        ident(&tokens, i).is_some_and(|s| {
            s.eq_ignore_ascii_case("class")
                || s.eq_ignore_ascii_case("interface")
                || s.eq_ignore_ascii_case("trait")
        }) && !matches!(
            i.checked_sub(1).map(|k| &tokens[k].kind),
            Some(Kind::DoubleColon)
        ) && ident(&tokens, i + 1).is_some()
    }) else {
        return ParsedType::default();
    };
    let mut out = ParsedType::default();
    let mut i = at + 2;
    while i < tokens.len() && tokens[i].kind != Kind::Open('{') {
        if ident(&tokens, i).is_some_and(|s| s.eq_ignore_ascii_case("extends")) {
            i += 1;
            while i < tokens.len()
                && tokens[i].kind != Kind::Open('{')
                && !ident(&tokens, i).is_some_and(|s| s.eq_ignore_ascii_case("implements"))
            {
                if let Some(p) = ident(&tokens, i) {
                    out.parents.push(p.to_owned());
                }
                i += 1;
            }
            continue;
        }
        i += 1;
    }
    if i >= tokens.len() {
        return out;
    }
    let body_end = matching_close(&tokens, i);
    let mut depth = 0usize;
    let mut j = i;
    while j < body_end {
        match &tokens[j].kind {
            Kind::Open(_) => depth += 1,
            Kind::Close(_) => depth = depth.saturating_sub(1),
            Kind::Ident(w) if depth == 1 && w.eq_ignore_ascii_case("use") => {
                j += 1;
                while j < body_end && !matches!(tokens[j].kind, Kind::Semicolon | Kind::Open('{')) {
                    if let Some(t) = ident(&tokens, j) {
                        out.traits.push(t.to_owned());
                    }
                    j += 1;
                }
                if tokens.get(j).is_some_and(|t| t.kind == Kind::Open('{')) {
                    j = matching_close(&tokens, j) + 1;
                    continue;
                }
            }
            Kind::Ident(f) if depth == 1 && f.eq_ignore_ascii_case("function") => {
                if let Some(name) = ident(&tokens, j + 1) {
                    out.methods
                        .push((name.to_owned(), tokens[j + 1].start, tokens[j + 1].end));
                    let mut b = j + 2;
                    while b < body_end
                        && !matches!(tokens[b].kind, Kind::Open('{') | Kind::Semicolon)
                    {
                        if tokens[b].kind == Kind::Open('(') {
                            b = matching_close(&tokens, b);
                        }
                        b += 1;
                    }
                    if tokens.get(b).is_some_and(|t| t.kind == Kind::Open('{')) {
                        j = matching_close(&tokens, b) + 1;
                        continue;
                    }
                    j = b + 1;
                    continue;
                }
            }
            _ => {}
        }
        j += 1;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use openidea_plugin::mock::MockHost;

    fn project() -> Project {
        openidea_plugin::host::projects().unwrap().remove(0)
    }

    #[test]
    fn resolves_direct_app_resolve_and_make_calls() {
        let host = MockHost::install();
        host.add_file(
            "composer.json",
            r#"{"autoload":{"psr-4":{"App\\":"app/"}}}"#,
        );
        host.add_file(
            "app/Services/OrderService.php",
            "<?php\nnamespace App\\Services;\nclass OrderService\n{\n    public function process(int $id): void {}\n}\n",
        );
        let p = project();
        let cases = [
            "<?php\nuse App\\Services\\OrderService;\napp(OrderService::class)->process(1);\n",
            "<?php\nuse App\\Services\\OrderService;\napp(OrderService::class, ['x' => foo()])->process(1);\n",
            "<?php\nuse App\\Services\\OrderService;\napp(OrderService::class)\n    ?->process(1);\n",
            "<?php\nuse App\\Services\\OrderService;\nresolve(OrderService::class)->process(1);\n",
            "<?php\nuse App\\Services\\OrderService;\nuse Illuminate\\Support\\Facades\\App;\nApp::make(OrderService::class)->process(1);\n",
            "<?php\nuse App\\Services\\OrderService;\napp()->makeWith(OrderService::class, ['a' => 1])->process(1);\n",
            "<?php\nuse App\\Services\\OrderService;\n$this->app->make(OrderService::class)->process(1);\n",
            "<?php\n\\app(\\App\\Services\\OrderService::class)->process(1);\n",
        ];
        for src in cases {
            let cursor = src.find("process").unwrap() + 2;
            let loc = definition(&p, "/project", src, cursor).expect(src);
            assert_eq!(loc.path, "/project/app/Services/OrderService.php");
            assert_eq!(loc.range.start.line, 4);
        }
    }

    #[test]
    fn resolves_local_variable_assigned_from_container() {
        let host = MockHost::install();
        host.add_file(
            "composer.json",
            r#"{"autoload":{"psr-4":{"App\\":"app/"}}}"#,
        );
        host.add_file(
            "app/Services/LogService.php",
            "<?php\nnamespace App\\Services;\nclass LogService\n{\n    public function record(): void {}\n}\n",
        );
        let p = project();
        let src = "<?php\nuse App\\Services\\LogService;\nclass C {\n    public function handle() {\n        $svc = app(LogService::class);\n        $svc->record();\n    }\n}\n";
        let cursor = src.find("record").unwrap() + 1;
        let loc = definition(&p, "/project", src, cursor).expect("local variable jump");
        assert_eq!(loc.path, "/project/app/Services/LogService.php");
        assert_eq!(loc.range.start.line, 4);
    }

    #[test]
    fn follows_inheritance_traits_interfaces_and_vendor_psr4() {
        let host = MockHost::install();
        host.add_file(
            "composer.json",
            r#"{"require":{"nwidart/laravel-modules":"^10.0"},"autoload":{"psr-4":{"App\\":"app/"}}}"#,
        );
        host.add_file(
            "Modules/Billing/Services/BaseBilling.php",
            "<?php\nnamespace Modules\\Billing\\Services;\nuse Modules\\Billing\\Traits\\Auditable;\nabstract class BaseBilling\n{\n    use Auditable;\n    public function charge(): void {}\n}\n",
        );
        host.add_file(
            "Modules/Billing/Traits/Auditable.php",
            "<?php\nnamespace Modules\\Billing\\Traits;\ntrait Auditable\n{\n    public function writeAudit(): void {}\n}\n",
        );
        host.add_file(
            "Modules/Billing/Services/InvoiceService.php",
            "<?php\nnamespace Modules\\Billing\\Services;\nclass InvoiceService extends BaseBilling {}\n",
        );
        host.add_file(
            "app/Contracts/Mailer.php",
            "<?php\nnamespace App\\Contracts;\ninterface Mailer\n{\n    public function deliver(): void;\n}\n",
        );
        host.add_file(
            "vendor/composer/autoload_psr4.php",
            "<?php\nreturn array(\n    'Acme\\\\Sdk\\\\' => array($vendorDir . '/acme/sdk/src'),\n);\n",
        );
        host.add_file(
            "vendor/acme/sdk/src/Client.php",
            "<?php\nnamespace Acme\\Sdk;\nclass Client\n{\n    public function ping(): bool { return true; }\n}\n",
        );
        let p = project();

        let inherited = "<?php\nuse Modules\\Billing\\Services\\InvoiceService;\napp(InvoiceService::class)->charge();\n";
        let loc = definition(
            &p,
            "/project",
            inherited,
            inherited.find("charge").unwrap() + 1,
        )
        .expect("inherited method");
        assert_eq!(
            loc.path,
            "/project/Modules/Billing/Services/BaseBilling.php"
        );
        assert_eq!(loc.range.start.line, 6);

        let from_trait = "<?php\nuse Modules\\Billing\\Services\\InvoiceService;\napp(InvoiceService::class)->writeAudit();\n";
        let loc = definition(
            &p,
            "/project",
            from_trait,
            from_trait.find("writeAudit").unwrap() + 1,
        )
        .expect("trait method");
        assert_eq!(loc.path, "/project/Modules/Billing/Traits/Auditable.php");
        assert_eq!(loc.range.start.line, 4);

        let contract = "<?php\nuse App\\Contracts\\Mailer;\nresolve(Mailer::class)->deliver();\n";
        let loc = definition(
            &p,
            "/project",
            contract,
            contract.find("deliver").unwrap() + 1,
        )
        .expect("interface method");
        assert_eq!(loc.path, "/project/app/Contracts/Mailer.php");
        assert_eq!(loc.range.start.line, 4);

        let vendor = "<?php\nuse Acme\\Sdk\\Client;\napp(Client::class)->ping();\n";
        let loc = definition(&p, "/project", vendor, vendor.find("ping").unwrap() + 1)
            .expect("vendor psr4 method");
        assert_eq!(loc.path, "/project/vendor/acme/sdk/src/Client.php");
        assert_eq!(loc.range.start.line, 4);
    }

    #[test]
    fn ignores_non_method_positions_and_missing_methods() {
        let host = MockHost::install();
        host.add_file(
            "composer.json",
            r#"{"autoload":{"psr-4":{"App\\":"app/"}}}"#,
        );
        host.add_file(
            "app/Services/OrderService.php",
            "<?php\nnamespace App\\Services;\nclass OrderService\n{\n    public function process(): void {}\n}\n",
        );
        let p = project();
        let src = "<?php\nuse App\\Services\\OrderService;\napp(OrderService::class)->process();\n";
        assert!(
            definition(
                &p,
                "/project",
                src,
                src.find("OrderService::class").unwrap() + 2
            )
            .is_none()
        );
        let missing =
            "<?php\nuse App\\Services\\OrderService;\napp(OrderService::class)->missingMethod();\n";
        assert!(
            definition(
                &p,
                "/project",
                missing,
                missing.find("missingMethod").unwrap() + 2
            )
            .is_none()
        );
    }
}
