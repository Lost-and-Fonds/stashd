<?php

declare(strict_types=1);

namespace App\Integration;

use Tempest\Console\Console;
use Tempest\Console\ConsoleCommand;

/**
 * Install snapshots and exercise registered external Inputs without admitting work.
 */
final readonly class PluginCommands
{
    /**
     * Use the same registry for installation and runner lookups.
     */
    public function __construct(
        private Console $console,
        private PluginPackages $packages,
        private ExternalInputRunner $runner,
    ) {}

    /**
     * Register a prepared package without executing its components.
     */
    #[ConsoleCommand(name: 'plugin:install', description: 'Validate and install a private snapshot of an unpacked plugin package.')]
    public function install(string $directory): void
    {
        $this->console->writeRaw(json_encode($this->packages->install($directory), JSON_THROW_ON_ERROR) . PHP_EOL);
    }

    /**
     * Invoke one credentialless method on an explicitly selected plugin revision.
     */
    #[ConsoleCommand(name: 'input:external', description: 'Probe or resolve a source with a specific installed external Input revision.')]
    public function invoke(string $plugin, string $revision, string $component, string $operation, string $reference, int $timeout = 10): void
    {
        $result = $this->runner->invoke($plugin, $revision, $component, $operation, $reference, $timeout);
        $this->console->writeRaw(json_encode($result, JSON_THROW_ON_ERROR) . PHP_EOL);
    }
}
