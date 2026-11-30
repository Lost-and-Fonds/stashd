<?php

declare(strict_types=1);

namespace App\Integration\Migrations;

use Tempest\Database\Config\DatabaseDialect;
use Tempest\Database\Database;
use Tempest\Database\MigratesUp;
use Tempest\Database\QueryStatement;
use Tempest\Database\QueryStatements\AlterTableStatement;
use Tempest\Database\QueryStatements\CompoundStatement;
use Tempest\Database\QueryStatements\RawStatement;
use Tempest\Database\QueryStatements\TextStatement;
use Tempest\Database\ShouldMigrate;

/**
 * Keep the most recent exhaustive refresh baseline beside its immutable Input configuration.
 */
final class AddDiscoveryRefreshState implements MigratesUp, ShouldMigrate
{
    public string $name = '2026-11-30_add_discovery_refresh_state';

    /**
     * Add a nullable baseline and allow opaque strings in stored WIT records.
     */
    public function up(): QueryStatement
    {
        return new CompoundStatement(
            new AlterTableStatement('configurations')->add(new TextStatement('discovery_refresh_state', nullable: true)),
            new RawStatement('ALTER TABLE discovery_runs ALTER COLUMN coverage TYPE json'),
            new RawStatement('ALTER TABLE discovery_items ALTER COLUMN item TYPE json'),
        );
    }

    /**
     * Apply the change only to the PostgreSQL operational schema.
     */
    public function shouldMigrate(Database $database): bool
    {
        return $database->dialect === DatabaseDialect::POSTGRESQL;
    }
}
