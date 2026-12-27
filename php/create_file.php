<?php

$rel = str_replace('\\', '/', $argv[1] ?? '');
try {
    $files = new OpenIdeaFiles((string) getcwd());
    if (file_exists($files->path($rel))) {
        fwrite(STDERR, "$rel already exists\n");
        exit(2);
    }
    $files->write($rel, (string) stream_get_contents(STDIN), false);
} catch (RuntimeException $e) {
    fwrite(STDERR, $e->getMessage() . "\n");
    exit(1);
}
echo "ok\n";
