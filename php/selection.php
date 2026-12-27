<?php

$dir = 'storage/openidea';
$code = (string) stream_get_contents(STDIN);
try {
    token_get_all($code, TOKEN_PARSE);
} catch (ParseError $e) {
    $line = trim(explode("\n", $code)[$e->getLine() - 1] ?? '');
    fwrite(STDERR, $e->getMessage() . ($line === '' ? '' : " in: $line") . "\n");
    exit(2);
}
try {
    $files = new OpenIdeaFiles((string) getcwd());
    $files->folder($dir);
    if (! $files->has($dir . '/.gitignore')) {
        $files->write($dir . '/.gitignore', "*\n");
    }
    $files->write($dir . '/selection.php', $code);
} catch (RuntimeException $e) {
    fwrite(STDERR, $e->getMessage() . "\n");
    exit(1);
}
echo "ok\n";
