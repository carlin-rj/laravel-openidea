<?php

$base = getcwd();
$action = $argv[1] ?? 'status';
$dir = 'storage/openidea';
$file = $dir . '/Recorder.php';
$autoload = 'vendor/autoload.php';
$marker = '/* openidea-recorder */';

$emit = static function (array $data): void {
    echo "\n@@openidea@@" . json_encode($data, JSON_UNESCAPED_SLASHES) . "\n";
};

$unhook = static function (string $code) use ($marker): string {
    $quoted = preg_quote($marker, '/');
    return preg_replace('/\$__openideaLoader = (.*?);\s*' . $quoted . '.*?' . $quoted . '\s*return \$__openideaLoader;/s', 'return $1;', $code);
};

set_exception_handler(static function (Throwable $e) use ($emit): void {
    $emit(['ok' => false, 'error' => $e->getMessage()]);
    exit(1);
});
$files = new OpenIdeaFiles($base);

$prepare = static function () use ($files, $dir): void {
    $files->folder($dir);
    $files->own($dir);
    if (! $files->has($dir . '/.gitignore') || $files->read($dir . '/.gitignore') !== "*\n") {
        $files->write($dir . '/.gitignore', "*\n");
    }
};

$tidy = static function () use ($files, $dir): void {
    $path = $files->path($dir);
    if (is_dir($path) && array_diff(scandir($path) ?: [], ['.', '..', '.gitignore']) === []) {
        $files->remove($dir . '/.gitignore');
        @rmdir($path);
    }
};

if ($action === 'helpers') {
    $content = (string) stream_get_contents(STDIN);
    $path = $dir . '/ide-helpers.php';
    if ($content === '') {
        $files->remove($path);
        $tidy();
        $emit(['ok' => true, 'written' => false]);
        exit(0);
    }
    $prepare();
    $files->write($path, $content);
    $emit(['ok' => true, 'written' => true]);
    exit(0);
}

if ($action === 'hub') {
    $index = (string) stream_get_contents(STDIN);
    $sections = array_values(array_filter(array_map('trim', explode("\n", $index)), static fn ($s) => preg_match('/^[A-Za-z0-9_-]+$/', $s) === 1));
    $hub = $dir . '/hub';
    $prepare();
    $folder = $files->folder($hub);
    $files->own($hub);
    foreach (scandir($folder) ?: [] as $name) {
        if (str_ends_with($name, '.laravel-hub') && ! in_array(basename($name, '.laravel-hub'), $sections, true)) {
            $files->remove($hub . '/' . $name);
        }
    }
    foreach ($sections as $section) {
        $path = $hub . '/' . $section . '.laravel-hub';
        $content = json_encode(['section' => $section]) . "\n";
        if (! $files->has($path) || $files->read($path) !== $content) {
            $files->write($path, $content);
        }
    }
    $files->write($hub . '/sections', $index);
    $emit(['ok' => true, 'sections' => count($sections)]);
    exit(0);
}

$lint = static function (string $rel) use ($files): ?string {
    $out = @shell_exec(escapeshellarg(PHP_BINARY) . ' -l ' . escapeshellarg($files->path($rel)) . ' 2>&1');
    return is_string($out) && str_contains($out, 'No syntax errors') ? null : trim((string) $out);
};

if ($action === 'install') {
    if (! $files->has($autoload)) {
        $emit(['ok' => false, 'error' => 'vendor/autoload.php is missing; run composer install']);
        exit(1);
    }
    $source = (string) stream_get_contents(STDIN);
    if (! str_contains($source, 'RecorderServiceProvider')) {
        $emit(['ok' => false, 'error' => 'empty recorder source']);
        exit(1);
    }
    $prepare();
    $files->write($file, $source);
    $error = $lint($file);
    if ($error !== null) {
        $files->remove($file);
        $emit(['ok' => false, 'error' => 'recorder does not compile on this PHP: ' . $error]);
        exit(1);
    }
    $code = $unhook($files->read($autoload));
    $hook = '$__openideaLoader = $1; ' . $marker . " if (is_file(\$__openideaRecorder = __DIR__ . '/../storage/openidea/Recorder.php')) { require_once \$__openideaRecorder; } " . $marker . ' return $__openideaLoader;';
    $patched = preg_replace('/return\s+(ComposerAutoloaderInit\w+::getLoader\(\));/', $hook, $code, 1, $count);
    if ($count !== 1) {
        $emit(['ok' => false, 'error' => 'vendor/autoload.php has an unexpected shape']);
        exit(1);
    }
    $files->write($autoload . '.openidea', $patched);
    $error = $lint($autoload . '.openidea');
    $files->remove($autoload . '.openidea');
    if ($error !== null) {
        $emit(['ok' => false, 'error' => 'could not hook vendor/autoload.php: ' . $error]);
        exit(1);
    }
    $files->write($autoload, $patched);
    $emit(['ok' => true, 'active' => true]);
    exit(0);
}

if ($action === 'uninstall') {
    if ($files->has($autoload)) {
        $code = $files->read($autoload);
        $clean = $unhook($code);
        if ($clean !== $code) {
            $files->write($autoload, $clean);
        }
    }
    $files->remove($file);
    $tidy();
    $emit(['ok' => true, 'active' => false]);
    exit(0);
}


$agentMarker = ['<!-- laravel-openidea:start -->', '<!-- laravel-openidea:end -->'];
$jsonFiles = [
    '.mcp.json' => ['key' => 'mcpServers', 'stdio' => false, 'always' => true],
    '.cursor/mcp.json' => ['key' => 'mcpServers', 'stdio' => false, 'always' => false],
    '.vscode/mcp.json' => ['key' => 'servers', 'stdio' => true, 'always' => false],
    '.junie/mcp/mcp.json' => ['key' => 'mcpServers', 'stdio' => false, 'always' => false],
    '.gemini/settings.json' => ['key' => 'mcpServers', 'stdio' => false, 'always' => false],
];
$writeJson = static function (string $rel, array $data) use ($files): void {
    $json = (string) json_encode($data, JSON_PRETTY_PRINT | JSON_UNESCAPED_SLASHES | JSON_UNESCAPED_UNICODE);
    $json = preg_replace_callback('/^(?: {4})+/m', static fn ($m) => str_repeat(' ', intdiv(strlen($m[0]), 2)), $json);
    $files->write($rel, $json . "\n");
};
$guides = ['AGENTS.md', 'CLAUDE.md', 'GEMINI.md', '.github/copilot-instructions.md', '.junie/guidelines.md'];
$boostGuide = '.ai/guidelines/laravel-openidea.md';
$linked = static fn (): array => array_values(array_filter([...array_keys($jsonFiles), ...$guides, $boostGuide], static fn ($f) => ! $files->safe($f)));
$stripBlock = static function (string $text) use ($agentMarker): string {
    $a = strpos($text, $agentMarker[0]);
    $b = strpos($text, $agentMarker[1]);
    if ($a === false || $b === false || $b < $a) {
        return $text;
    }
    return rtrim(substr($text, 0, $a)) . "\n" . ltrim(substr($text, $b + strlen($agentMarker[1])));
};
$agentStatus = static function () use ($base, $files, $jsonFiles, $agentMarker, $dir): array {
    $configured = [];
    foreach ($jsonFiles as $name => $spec) {
        $data = is_file($base . '/' . $name) ? json_decode((string) file_get_contents($base . '/' . $name), true) : null;
        if (isset($data[$spec['key']]['laravel-openidea'])) {
            $configured[] = $name;
        }
    }
    $guidelines = [];
    foreach (['AGENTS.md', 'CLAUDE.md', 'GEMINI.md', '.github/copilot-instructions.md', '.junie/guidelines.md', '.ai/guidelines/laravel-openidea.md'] as $f) {
        if (is_file($base . '/' . $f) && (str_contains((string) file_get_contents($base . '/' . $f), $agentMarker[0]) || str_ends_with($f, 'laravel-openidea.md'))) {
            $guidelines[] = $f;
        }
    }
    $boost = is_dir($base . '/vendor/laravel/boost');
    $boostFiles = array_values(array_filter(['boost.json', '.mcp.json', 'AGENTS.md', 'CLAUDE.md', '.cursor/mcp.json', '.vscode/mcp.json', '.junie/mcp/mcp.json', '.github/copilot-instructions.md', '.ai/guidelines'], static fn ($f) => file_exists($base . '/' . $f)));
    return ['server' => $files->safe($dir . '/mcp.php') && $files->has($dir . '/mcp.php'), 'configured' => $configured, 'guidelines' => $guidelines, 'boost' => $boost, 'present' => $boostFiles];
};

$writeMcp = static function (array $payload) use ($dir, $files): void {
    $level = in_array($payload['access'] ?? 'read', ['read', 'write', 'full'], true) ? $payload['access'] : 'read';
    $wanted = [
        'mcp.php' => $payload['mcp'] ?? null,
        'install.php' => $payload['install'] ?? null,
        'recorder.source' => $payload['recorder'] ?? null,
        'mcp-access.json' => json_encode(['level' => $level]) . "\n",
    ];
    foreach (array_keys($wanted) as $name) {
        $files->path($dir . '/' . $name);
    }
    foreach ($wanted as $name => $content) {
        $path = $dir . '/' . $name;
        if (is_string($content) && $content !== '' && $files->read($path) !== $content) {
            $files->write($path, $content);
        }
    }
};

if ($action === 'mcp-sync') {
    $payload = json_decode((string) stream_get_contents(STDIN), true);
    if (! is_array($payload) || empty($payload['mcp']) || ! $files->has($dir . '/mcp.php')) {
        $emit(['ok' => true, 'synced' => false]);
        exit(0);
    }
    $writeMcp($payload);
    $emit(['ok' => true, 'synced' => true]);
    exit(0);
}

if ($action === 'agents') {
    $payload = json_decode((string) stream_get_contents(STDIN), true);
    if (! is_array($payload) || empty($payload['mcp']) || empty($payload['command'])) {
        $emit(['ok' => false, 'error' => 'missing payload']);
        exit(1);
    }
    $prepare();
    $writeMcp($payload);
    $server = ['command' => $payload['command'], 'args' => $payload['args']];
    foreach ($jsonFiles as $name => $spec) {
        if (! $files->safe($name) || (! $spec['always'] && ! is_dir(dirname($files->path($name))))) {
            continue;
        }
        $data = $files->has($name) ? json_decode($files->read($name), true) : [];
        if (! is_array($data)) {
            continue;
        }
        $data[$spec['key']] = ($data[$spec['key']] ?? []) + [];
        $data[$spec['key']]['laravel-openidea'] = $spec['stdio'] ? ['type' => 'stdio'] + $server : $server;
        $writeJson($name, $data);
    }
    $guide = (string) ($payload['guidelines'] ?? '');
    $boost = is_dir($base . '/vendor/laravel/boost');
    if ($boost && $files->safe($boostGuide)) {
        $files->write($boostGuide, $guide);
    }
    $present = array_values(array_filter($guides, static fn ($f) => is_file($base . '/' . $f)));
    foreach ($boost ? [] : ($present === [] ? ['AGENTS.md'] : $present) as $name) {
        if (! $files->safe($name)) {
            continue;
        }
        $text = rtrim($stripBlock($files->read($name)));
        $files->write($name, $text . ($text === '' ? '' : "\n\n") . $agentMarker[0] . "\n" . trim($guide) . "\n" . $agentMarker[1] . "\n");
    }
    $emit(['ok' => true, 'linked' => $linked()] + $agentStatus());
    exit(0);
}

if ($action === 'agents-off') {
    $files->path($dir);
    foreach ($jsonFiles as $name => $spec) {
        if (! $files->safe($name) || ! $files->has($name)) {
            continue;
        }
        $data = json_decode($files->read($name), true);
        if (! is_array($data) || ! isset($data[$spec['key']]['laravel-openidea'])) {
            continue;
        }
        unset($data[$spec['key']]['laravel-openidea']);
        if ($data[$spec['key']] === []) {
            unset($data[$spec['key']]);
        }
        $data === [] ? $files->remove($name) : $writeJson($name, $data);
    }
    foreach ($guides as $name) {
        if ($files->safe($name) && str_contains($files->read($name), $agentMarker[0])) {
            $text = rtrim($stripBlock($files->read($name))) . "\n";
            trim($text) === '' ? $files->remove($name) : $files->write($name, $text);
        }
    }
    if ($files->safe($boostGuide)) {
        $files->remove($boostGuide);
    }
    foreach (['mcp.php', 'install.php', 'recorder.source', 'mcp-access.json'] as $name) {
        $files->remove($dir . '/' . $name);
    }
    $tidy();
    $emit(['ok' => true, 'linked' => $linked()] + $agentStatus());
    exit(0);
}

if ($action === 'agents-status') {
    $emit(['ok' => true] + $agentStatus());
    exit(0);
}

if ($action === 'clear') {
    foreach (['', '.1'] as $suffix) {
        $files->remove('storage/logs/openidea-audit.jsonl' . $suffix);
    }
    $emit(['ok' => true]);
    exit(0);
}

$emit(['ok' => true, 'active' => $files->has($file) && str_contains($files->read($autoload), $marker)]);
