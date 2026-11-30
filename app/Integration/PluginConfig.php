<?php

declare(strict_types=1);

namespace App\Integration;

/**
 * Set the host-owned directory for installed plugin revisions.
 */
final readonly class PluginConfig
{
    /**
     * Keep package storage separate from the Vault and operator source directories.
     */
    public function __construct(
        public string $root,
    ) {}
}
