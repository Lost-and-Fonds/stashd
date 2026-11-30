<?php

declare(strict_types=1);

namespace App\Integration;

use FilesystemIterator;
use Opis\JsonSchema\Validator;
use RecursiveDirectoryIterator;
use RecursiveIteratorIterator;
use RuntimeException;
use SplFileInfo;

use function Tempest\Support\Filesystem\create_directory;
use function Tempest\Support\Filesystem\delete_directory;

/**
 * Install private, content-addressed package snapshots and resolve Input executables.
 *
 * The import source is an operator-prepared unpacked package; no archive hooks,
 * Composer scripts, or component processes run at import time.
 */
final readonly class PluginPackages
{
    /**
     * Use one host-owned package directory for installation and exact lookup.
     */
    public function __construct(
        private PluginConfig $config,
    ) {}

    /**
     * Copy, validate, and atomically register a snapshot without replacing prior revisions.
     *
     * @return array{id: string, version: string, revision: string, components: list<string>}
     */
    public function install(string $source): array
    {
        $root = $this->root();
        $source = realpath($source);
        if ($source === false || $source === '/' || ! is_dir($source) || str_starts_with($source . '/', $root . '/') || str_starts_with($root . '/', $source . '/')) {
            throw new RuntimeException('Choose an unpacked package directory outside the package store.');
        }

        $temporary = $root . '/.install-' . bin2hex(random_bytes(12));
        create_directory($temporary, 0o700);
        try {
            $revision = $this->snapshot($source, $temporary);
            $manifest = $this->manifest($temporary);
            $destination = $root . '/' . $revision;
            if (! is_dir($destination) && ! @rename($temporary, $destination) && ! is_dir($destination)) {
                throw new RuntimeException('Could not register the installed package revision.');
            }

            if (is_link($destination) || $this->snapshot($destination) !== $revision) {
                throw new RuntimeException('Installed plugin revision failed its integrity check.');
            }

            return [
                'id' => $manifest['id'],
                'version' => $manifest['version'],
                'revision' => $revision,
                'components' => array_map(strval(...), array_keys($manifest['components'])),
            ];
        } finally {
            if (is_dir($temporary)) {
                delete_directory($temporary);
            }
        }
    }

    /**
     * Resolve only the requested revision and logical Input component.
     *
     * @return array{root: string, executable: string}
     */
    public function input(string $plugin, string $revision, string $component): array
    {
        if (preg_match('/\\A[a-f0-9]{64}\\z/', $revision) !== 1) {
            throw new RuntimeException('An installed SHA-256 plugin revision is required.');
        }

        $root = $this->root() . '/' . $revision;
        if (! is_dir($root) || is_link($root) || $this->snapshot($root) !== $revision) {
            throw new RuntimeException('Installed plugin revision is missing or has changed.');
        }

        $manifest = $this->manifest($root);
        $entry = $manifest['components'][$component] ?? null;
        if ($manifest['id'] !== $plugin || $entry === null || $entry['world'] !== 'input-world') {
            throw new RuntimeException('This revision does not contain the requested Input component.');
        }

        return ['root' => $root, 'executable' => $entry['executable']];
    }

    /**
     * Require a runtime directory explicitly chosen by the host operator.
     */
    private function root(): string
    {
        if (! str_starts_with($this->config->root, '/') || $this->config->root === '/') {
            throw new RuntimeException('Set STASHD_PLUGIN_ROOT to a private absolute directory.');
        }

        create_directory($this->config->root, 0o700);
        $root = realpath($this->config->root);
        $mode = $root === false ? false : fileperms($root);
        if ($root === false || $root === '/' || $mode === false || ($mode & 0o077) !== 0) {
            throw new RuntimeException('Plugin storage must be private to the Core service account.');
        }

        return $root;
    }

    /**
     * Hash paths, executable bits and bytes in a stable order, optionally copying them into private storage.
     * This directory import accepts regular files only, so the snapshot never follows caller-provided links.
     */
    private function snapshot(string $root, ?string $destination = null): string
    {
        $entries = new RecursiveIteratorIterator(new RecursiveDirectoryIterator($root, FilesystemIterator::SKIP_DOTS), RecursiveIteratorIterator::SELF_FIRST);
        $inventory = [];
        $bytes = 0;
        foreach ($entries as $entry) {
            /** @var SplFileInfo $entry */
            $relative = substr($entry->getPathname(), strlen($root) + 1);
            if ($entry->isLink() || count($inventory) >= 10_000 || substr_count($relative, '/') > 64) {
                throw new RuntimeException('Plugin import contains a link or exceeds its entry or depth limit.');
            }

            if ($entry->isDir()) {
                $inventory[$relative] = ['directory'];
                if ($destination !== null) {
                    create_directory($destination . '/' . $relative, 0o700);
                }

                continue;
            }

            $size = $entry->isFile() ? $entry->getSize() : false;
            if ($size === false || ($bytes += $size) > 268_435_456) {
                throw new RuntimeException('Plugin import contains a special file or exceeds 256 MiB.');
            }

            $file = $entry->getPathname();
            $mode = ($entry->getPerms() & 0o111) === 0 ? 0o400 : 0o500;
            if ($destination !== null) {
                $target = $destination . '/' . $relative;
                if (! copy($file, $target) || ! chmod($target, $mode)) {
                    throw new RuntimeException('Could not copy the plugin entry.');
                }

                $file = $target;
            }

            $inventory[$relative] = [$mode, hash_file('sha256', $file) ?: throw new RuntimeException('Could not hash the plugin entry.')];
        }

        ksort($inventory, SORT_STRING);

        return hash('sha256', json_encode($inventory, JSON_THROW_ON_ERROR));
    }

    /**
     * Validate the published manifest schema and resolve every declared artifact before launch.
     *
     * @return array{id: string, version: string, components: array<array-key, array{world: string, executable: string}>}
     */
    private function manifest(string $root): array
    {
        $file = $root . '/stashd-plugin.json';
        if (! is_file($file)) {
            throw new RuntimeException('Missing or oversized stashd-plugin.json.');
        }

        $bytes = file_get_contents($file, length: 65_537);
        if ($bytes === false || strlen($bytes) > 65_536) {
            throw new RuntimeException('Could not read the plugin manifest.');
        }

        $manifest = PluginJson::object($bytes);
        $schema = file_get_contents(dirname(__DIR__, 2) . '/vendor/stashd/plugin-api/schema/plugin-package.schema.json');
        if ($schema === false) {
            throw new RuntimeException('Could not read the published manifest schema.');
        }

        // Opis uses PCRE, which spells the schema's ECMAScript Unicode escapes differently.
        $schema = strtr($schema, ['\\\\u0000' => '\\\\x{00}', '\\\\u001F' => '\\\\x{1f}', '\\\\u007F' => '\\\\x{7f}']);
        if (! new Validator()->validate($manifest, PluginJson::object($schema))->isValid()) {
            throw new RuntimeException('Invalid plugin component manifest.');
        }

        if ($manifest->contract !== 'stashd:plugin@0.19.0') {
            throw new RuntimeException('Unsupported plugin wire contract.');
        }

        /** @var array<array-key, \stdClass> $declared */
        $declared = get_object_vars((object) $manifest->components);
        $components = [];
        foreach ($declared as $name => $entry) {
            $components[$name] = [
                'world' => (string) $entry->world,
                'executable' => $this->executable($root, (string) $entry->artifact),
            ];
        }

        return ['id' => (string) $manifest->id, 'version' => (string) $manifest->version, 'components' => $components];
    }

    /**
     * Normalize the logical path before resolving it inside the installed snapshot.
     */
    private function executable(string $root, string $path): string
    {
        if ($path === '' || str_starts_with($path, '/') || preg_match('/[:\x5c\x00-\x1f\x7f]/', $path) === 1) {
            throw new RuntimeException('Invalid component artifact path.');
        }

        $parts = [];
        foreach (explode('/', $path) as $part) {
            if ($part === '' || $part === '.') {
                continue;
            }

            if ($part === '..') {
                if ($parts === []) {
                    throw new RuntimeException('Component artifact escapes its package.');
                }

                array_pop($parts);
                continue;
            }

            $parts[] = $part;
        }

        $resolved = realpath($root . '/' . implode('/', $parts));
        if ($resolved === false || ! str_starts_with($resolved, $root . '/') || ! is_file($resolved) || ! is_executable($resolved)) {
            throw new RuntimeException('Component artifact is missing, outside its package, or not executable.');
        }

        return substr($resolved, strlen($root) + 1);
    }
}
