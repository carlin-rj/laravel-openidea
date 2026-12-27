<?php

$php = dirname(__DIR__, 2) . '/php';
$failures = 0;
$count = 0;
const SENTINEL = "keep me\n";
const OWNER = 1234;
$asRoot = function_exists('posix_geteuid') && posix_geteuid() === 0;

function script(string $php, string $name): string
{
    $prelude = is_file($php . '/files.php') && $name !== 'mcp.php' ? file_get_contents($php . '/files.php') : '';
    return $prelude . file_get_contents("$php/$name");
}

function wipe(string $path): void
{
    if (is_link($path)) {
        @unlink($path) || @rmdir($path);
        return;
    }
    if (! is_dir($path)) {
        @unlink($path);
        return;
    }
    foreach (array_diff(scandir($path), ['.', '..']) as $item) {
        wipe($path . '/' . $item);
    }
    rmdir($path);
}

function run(string $code, string $dir, array $args, string $input): array
{
    $file = dirname($dir) . '/script.php';
    file_put_contents($file, $code);
    $process = proc_open([PHP_BINARY, $file, ...$args], [0 => ['pipe', 'r'], 1 => ['pipe', 'w'], 2 => ['pipe', 'w']], $pipes, $dir);
    @fwrite($pipes[0], $input);
    fclose($pipes[0]);
    $out = stream_get_contents($pipes[1]) . stream_get_contents($pipes[2]);
    fclose($pipes[1]);
    fclose($pipes[2]);
    return [proc_close($process), $out];
}

function snapshot(string $dir): array
{
    $out = [];
    foreach (new RecursiveIteratorIterator(new RecursiveDirectoryIterator($dir, FilesystemIterator::SKIP_DOTS), RecursiveIteratorIterator::SELF_FIRST) as $item) {
        $out[substr($item->getPathname(), strlen($dir))] = [$item->isDir() ? null : file_get_contents($item->getPathname()), $item->getOwner(), $item->getPerms()];
    }
    ksort($out);
    return $out;
}

$autoload = "<?php\nreturn ComposerAutoloaderInitabc::getLoader();\n";
$payload = json_encode(['mcp' => '<?php // mcp', 'install' => '<?php // install', 'recorder' => '<?php // recorder', 'access' => 'read', 'command' => 'php', 'args' => ['x'], 'guidelines' => 'Guide']);
$recorder = file_get_contents($php . '/Recorder.php');
$jobs = json_encode(['tmp' => 'storage/framework/cache/openidea', 'jobs' => []]);

$actions = [
    'helpers' => ['install.php', ['helpers'], '<?php // stub', ['storage/openidea/ide-helpers.php', 'storage/openidea/.gitignore']],
    'helpers off' => ['install.php', ['helpers'], '', ['storage/openidea/ide-helpers.php']],
    'hub' => ['install.php', ['hub'], "routes\nmodels", ['storage/openidea/hub/routes.laravel-hub', 'storage/openidea/hub/sections', 'storage/openidea/hub/stale.laravel-hub']],
    'install' => ['install.php', ['install'], $recorder, ['storage/openidea/Recorder.php', 'vendor/autoload.php', 'vendor/autoload.php.openidea']],
    'uninstall' => ['install.php', ['uninstall'], '', ['storage/openidea/Recorder.php', 'vendor/autoload.php']],
    'mcp-sync' => ['install.php', ['mcp-sync'], $payload, ['storage/openidea/mcp.php', 'storage/openidea/install.php', 'storage/openidea/mcp-access.json']],
    'agents' => ['install.php', ['agents'], $payload, ['.mcp.json', 'AGENTS.md', 'CLAUDE.md', '.cursor/mcp.json', 'storage/openidea/mcp.php']],
    'agents-off' => ['install.php', ['agents-off'], '', ['.mcp.json', 'AGENTS.md', 'CLAUDE.md', 'storage/openidea/mcp.php']],
    'clear' => ['install.php', ['clear'], '', ['storage/logs/openidea-audit.jsonl']],
    'selection' => ['selection.php', [], '<?php echo 1;', ['storage/openidea/selection.php', 'storage/openidea/.gitignore']],
    'create file' => ['create_file.php', ['resources/views/new.blade.php'], '<p></p>', ['resources/views/new.blade.php']],
    'tools' => ['tools.php', [], $jobs, ['storage/framework/cache/openidea/x']],
];

$check = static function (string $name, bool $ok, string $detail = '') use (&$failures, &$count): void {
    $count++;
    if (! $ok) {
        $failures++;
        echo "FAIL  $name $detail\n";
    }
};

$fresh = static function () use ($autoload, $asRoot): array {
    $root = str_replace('\\', '/', (string) realpath(sys_get_temp_dir())) . '/openidea-links-' . bin2hex(random_bytes(6));
    foreach (['/project/vendor', '/project/storage/openidea', '/outside'] as $dir) {
        mkdir($root . $dir, 0777, true);
    }
    file_put_contents($root . '/project/vendor/autoload.php', $autoload);
    file_put_contents($root . '/project/storage/openidea/mcp.php', 'old');
    if ($asRoot) {
        chown($root . '/project', OWNER);
    }
    return [$root, $root . '/project', $root . '/outside'];
};

[$root, , $outside] = $fresh();
if (! @symlink($outside, $root . '/probe')) {
    echo "Symbolic links can't be created here; skipping\n";
    wipe($root);
    exit(getenv('CI') ? 1 : 0);
}
wipe($root);

foreach ($actions as $name => [$source, $args, $input, $targets]) {
    foreach ($targets as $target) {
        [$root, $project, $outside] = $fresh();
        $seed = match (basename($target)) {
            '.mcp.json', 'mcp.json' => '{"mcpServers":{"laravel-openidea":{},"other":{}}}',
            'AGENTS.md', 'CLAUDE.md' => "Mine\n<!-- laravel-openidea:start -->x<!-- laravel-openidea:end -->\n",
            'autoload.php' => $autoload,
            default => SENTINEL,
        };
        file_put_contents($outside . '/sentinel', $seed);
        @mkdir(dirname("$project/$target"), 0777, true);
        @unlink("$project/$target");
        symlink($outside . '/sentinel', "$project/$target");
        $before = snapshot($outside);
        [, $out] = run(script($php, $source), $project, $args, $input);
        $check("$name, linked file $target", snapshot($outside) === $before, trim($out));
        $check("$name, link kept $target", is_link("$project/$target"), trim($out));
        wipe($root);

        $parts = explode('/', dirname($target));
        for ($n = 1; $n <= count($parts) && $parts[0] !== '.'; $n++) {
            $link = implode('/', array_slice($parts, 0, $n));
            [$root, $project, $outside] = $fresh();
            wipe("$project/$link");
            @mkdir(dirname("$project/$link"), 0777, true);
            $rest = substr($target, strlen($link) + 1);
            @mkdir(dirname("$outside/$rest"), 0777, true);
            file_put_contents("$outside/$rest", $source === 'create_file.php' ? '' : $seed);
            if ($source === 'create_file.php') {
                unlink("$outside/$rest");
            }
            symlink($outside, "$project/$link");
            $before = snapshot($outside);
            [, $out] = run(script($php, $source), $project, $args, $input);
            $check("$name, linked folder $link for $target", snapshot($outside) === $before, trim($out));
            wipe($root);
        }
    }

    [$root, $project, $outside] = $fresh();
    [$code, $out] = run(script($php, $source), $project, $args, $input);
    $check("$name, no links", $code === 0, trim($out));
    $wrote = match ($name) {
        'helpers' => file_get_contents("$project/storage/openidea/ide-helpers.php") === $input,
        'hub' => is_file("$project/storage/openidea/hub/models.laravel-hub"),
        'install' => str_contains(file_get_contents("$project/vendor/autoload.php"), 'openidea-recorder') && ! file_exists("$project/vendor/autoload.php.openidea"),
        'mcp-sync' => file_get_contents("$project/storage/openidea/mcp.php") === '<?php // mcp',
        'agents' => isset(json_decode(file_get_contents("$project/.mcp.json"), true)['mcpServers']['laravel-openidea']) && str_contains(file_get_contents("$project/AGENTS.md"), 'Guide'),
        'selection' => file_get_contents("$project/storage/openidea/selection.php") === $input,
        'create file' => file_get_contents("$project/resources/views/new.blade.php") === $input,
        default => true,
    };
    $check("$name writes its files", $wrote, trim($out));
    if ($asRoot && is_file("$project/$targets[0]") && ! in_array($name, ['uninstall', 'agents-off'], true)) {
        $check("$name gives its files to the project's owner", fileowner("$project/$targets[0]") === OWNER);
    }
    $check("$name leaves no temporary file", array_filter(array_keys(snapshot($project)), static fn ($f) => str_contains($f, '.openidea-')) === []);
    wipe($root);
}

[$root, $project, $outside] = $fresh();
file_put_contents("$outside/sentinel", SENTINEL);
link("$outside/sentinel", "$project/storage/openidea/ide-helpers.php");
run(script($php, 'install.php'), $project, ['helpers'], '<?php // stub');
$check('helpers, hard link', file_get_contents("$outside/sentinel") === SENTINEL && file_get_contents("$project/storage/openidea/ide-helpers.php") === '<?php // stub');
wipe($root);

[$root, $project] = $fresh();
symlink($project, "$root/alias");
[$code] = run(script($php, 'install.php'), "$root/alias", ['helpers'], '<?php // stub');
$check('a project opened through a link still syncs', $code === 0 && is_file("$project/storage/openidea/ide-helpers.php"));
wipe($root);

foreach (['', '../up.php', '/abs.php', 'C:/abs.php', 'a/./b.php'] as $bad) {
    [$root, $project] = $fresh();
    [$code] = run(script($php, 'create_file.php'), $project, [$bad], 'x');
    $check("create file refuses \"$bad\"", $code !== 0);
    wipe($root);
}

foreach (['app/linked/a.php', 'app/a.php'] as $target) {
    [$root, $project, $outside] = $fresh();
    mkdir("$project/app");
    file_put_contents("$project/artisan", '');
    file_put_contents("$project/storage/openidea/mcp-access.json", '{"level":"write"}');
    file_put_contents("$outside/a.php", SENTINEL);
    symlink($outside, "$project/app/linked");
    symlink("$outside/a.php", "$project/app/a.php");
    $call = json_encode(['jsonrpc' => '2.0', 'id' => 1, 'method' => 'tools/call', 'params' => ['name' => 'format_code', 'arguments' => ['paths' => [$target]]]]);
    [, $out] = run(script($php, 'mcp.php'), $project, ['--worker'], $call);
    $check("format_code refuses $target", str_contains($out, 'goes through a link'), trim($out));
    wipe($root);
}

foreach (['openidea-audit.jsonl', 'logs'] as $linked) {
    [$root, $project, $outside] = $fresh();
    file_put_contents("$outside/openidea-audit.jsonl", SENTINEL);
    @mkdir("$project/storage", 0777, true);
    if ($linked === 'logs') {
        symlink($outside, "$project/storage/logs");
    } else {
        mkdir("$project/storage/logs");
        symlink("$outside/openidea-audit.jsonl", "$project/storage/logs/openidea-audit.jsonl");
    }
    $code = '<?php namespace Illuminate\Support { class ServiceProvider {} } namespace { require ' . var_export($php . '/Recorder.php', true) . '; (new OpenIdea\Recorder\Recorder($argv[1]))->write("log", []); }';
    run($code, $project, ["$project/storage/logs/openidea-audit.jsonl"], '');
    $check("recorder, linked $linked", file_get_contents("$outside/openidea-audit.jsonl") === SENTINEL);
    wipe($root);
}

echo $failures === 0 ? "All $count checks passed" . ($asRoot ? ' as root' : '') . "\n" : "$failures of $count checks failed\n";
exit($failures === 0 ? 0 : 1);
