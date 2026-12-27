<?php

final class OpenIdeaFiles
{
    private string $root;
    private string $given;

    public function __construct(string $base)
    {
        $root = realpath($base);
        if ($root === false || ! is_dir($root)) {
            throw new RuntimeException("cannot open the project folder $base");
        }
        $this->given = $base;
        $this->root = rtrim(str_replace('\\', '/', $root), '/');
    }

    public function path(string $rel): string
    {
        $rel = str_replace('\\', '/', $rel);
        $parts = explode('/', $rel);
        if (array_intersect($parts, ['', '.', '..']) !== [] || str_contains($rel, ':') || str_contains($rel, "\0")) {
            throw new RuntimeException("invalid path $rel");
        }
        clearstatcache(true);
        $path = $this->root;
        foreach ($parts as $i => $part) {
            $path .= '/' . $part;
            $real = @realpath($path);
            if (is_link($path) || ($real !== false && ! $this->same($real, $path))) {
                throw new RuntimeException(implode('/', array_slice($parts, 0, $i + 1)) . ' is a link; Laravel OpenIDEA only writes to real files and folders of the project');
            }
            if ($real === false && ! file_exists($path)) {
                return $this->root . '/' . $rel;
            }
        }
        return $path;
    }

    public function safe(string $rel): bool
    {
        try {
            $this->path($rel);
            return true;
        } catch (RuntimeException) {
            return false;
        }
    }

    public function has(string $rel): bool
    {
        return is_file($this->path($rel));
    }

    public function read(string $rel): string
    {
        $path = $this->path($rel);
        return is_file($path) ? (string) file_get_contents($path) : '';
    }

    public function folder(string $rel): string
    {
        $made = '';
        foreach (explode('/', $rel) as $part) {
            $made .= ($made === '' ? '' : '/') . $part;
            $path = $this->path($made);
            if (is_dir($path)) {
                continue;
            }
            if (! @mkdir($path, 0775) && ! is_dir($path)) {
                throw new RuntimeException("cannot create $made");
            }
            $this->own($made);
        }
        return $this->path($rel);
    }

    public function own(string $rel): void
    {
        $path = $this->path($rel);
        $uid = @fileowner($this->given);
        $gid = @filegroup($this->given);
        if ($uid !== false && $gid !== false && function_exists('posix_geteuid') && posix_geteuid() === 0) {
            @lchown($path, $uid);
            @lchgrp($path, $gid);
        }
    }

    public function write(string $rel, string $content, bool $replace = true): void
    {
        $dir = dirname($rel);
        if ($dir !== '.') {
            $this->folder($dir);
        }
        $path = $this->path($rel);
        if (file_exists($path) && (! $replace || ! is_file($path))) {
            throw new RuntimeException("$rel already exists");
        }
        $temp = ($dir === '.' ? '' : $dir . '/') . '.openidea-' . bin2hex(random_bytes(8));
        $file = $this->path($temp);
        $handle = @fopen($file, 'xb');
        if ($handle === false) {
            throw new RuntimeException("cannot write to the folder of $rel");
        }
        try {
            $done = fwrite($handle, $content) === strlen($content) && fflush($handle);
            fclose($handle);
            if (! $done) {
                throw new RuntimeException("cannot write $rel");
            }
            $mode = @fileperms($path);
            if ($mode !== false) {
                @chmod($file, $mode & 0777);
            }
            $this->own($temp);
            for ($try = 0; ! @rename($file, $this->path($rel)); $try++) {
                if ($try >= 5) {
                    throw new RuntimeException("cannot replace $rel");
                }
                usleep(20000);
            }
        } finally {
            if (is_file($file) && $this->safe($temp)) {
                @unlink($file);
            }
        }
    }

    public function remove(string $rel): void
    {
        $path = $this->path($rel);
        if (is_file($path)) {
            @unlink($path);
        }
    }

    private function same(string $real, string $path): bool
    {
        $real = str_replace('\\', '/', $real);
        return in_array(PHP_OS_FAMILY, ['Windows', 'Darwin'], true) ? strcasecmp($real, $path) === 0 : $real === $path;
    }
}
?>
