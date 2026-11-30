<?php

namespace App\Integration;

use App\Integration\DTO\DiscoveryBatch;
use App\Operations\Authority\PublicationAuthority;
use App\Operations\DTO\AssignmentContext;
use Closure;
use InvalidArgumentException;
use RuntimeException;
use Symfony\Component\Uid\Uuid;
use Tempest\Database\Query;

use function Tempest\Database\query;

/**
 * Save scan runs, found files, and the source locations seen across runs.
 *
 * Files and scan progress are saved together so a restart cannot lose a batch.
 * This class owns the PostgreSQL locks and queries; these records describe source
 * locations and do not establish canonical Item identities.
 */
final readonly class DiscoveryStore
{
    /**
     * Use the application database and schema name to keep scan locks separate.
     */
    public function __construct(
        private OperationsDatabase $database,
        private OperationsConfig $config,
        private PublicationAuthority $authority,
    ) {}

    /**
     * Prevent another caller from scanning the same Input until this connection releases its lock.
     *
     * PostgreSQL also releases the lock if the process dies.
     */
    public function lock(string $inputId): void
    {
        $row = $this->database->connect()->fetchFirst(new Query('SELECT pg_try_advisory_lock(hashtext(?), hashtext(?)) AS acquired', [$this->config->schema, $inputId]));
        if (($row['acquired'] ?? false) !== true) {
            throw new RuntimeException('Discovery is already running for this Input.');
        }
    }

    /**
     * Release the lock held by this connection for the Input.
     */
    public function unlock(string $inputId): void
    {
        $this->database->connect()->execute(new Query('SELECT pg_advisory_unlock(hashtext(?), hashtext(?))', [$this->config->schema, $inputId]));
    }

    /**
     * Resume an unfinished run if its settings still match, or create a new run.
     *
     * Changed settings or intent are rejected rather than mixed into an unfinished scan.
     * External runs retain their exact package selection and original refresh baseline.
     * The caller must hold the Input lock until this scan attempt ends.
     *
     * @param array{id: string, kind: string, component: string, settings: array<string, mixed>} $configuration
     * @return array{id: string, continuation: ?string}
     */
    public function start(array $configuration, string $intent = 'complete'): array
    {
        $database = $this->database->connect();
        if ($configuration['component'] === 'external') {
            if (! in_array($intent, ['complete', 'refresh'], true)) {
                throw new InvalidArgumentException('External discovery intent must be complete or refresh.');
            }

            $baseline = $intent === 'refresh'
                ? $database->fetchFirst(query('configurations')->select('discovery_refresh_state')->where('id', $configuration['id']))
                : null;
            $configuration['intent'] = $intent;
            $configuration['refresh_state'] = $baseline['discovery_refresh_state'] ?? null;
        } elseif ($intent !== 'complete') {
            throw new InvalidArgumentException('This Input supports only complete discovery.');
        }

        /** @var array{id: string, continuation: ?string, matches: bool}|null $row */
        $row = $database->fetchFirst(new Query(
            "SELECT id, continuation, configuration = CAST(? AS jsonb) AS matches FROM discovery_runs WHERE input_id = ? AND status = 'running'",
            [json_encode($configuration, JSON_THROW_ON_ERROR), $configuration['id']],
        ));
        if ($row !== null) {
            if ($row['matches'] !== true) {
                throw new RuntimeException('Cannot resume discovery under changed Input configuration.');
            }

            return ['id' => $row['id'], 'continuation' => $this->position($row['continuation'], $configuration['component'] === 'external')];
        }

        $id = Uuid::v7()->toString();
        $database->execute(query('discovery_runs')->insert(
            id: $id,
            input_id: $configuration['id'],
            configuration: json_encode($configuration, JSON_THROW_ON_ERROR),
            status: 'running',
        ));

        return ['id' => $id, 'continuation' => null];
    }

    /**
     * Load the configuration captured at admission, even if the package is missing.
     *
     * Workers always resume this snapshot. External refresh state is stored as a JSON
     * string inside it so PostgreSQL's JSONB does not reject an opaque NUL character.
     *
     * @return array{id: string, kind: string, component: string, settings: array<string, mixed>, intent?: string, refresh_state?: ?string}
     */
    public function configuration(string $id): array
    {
        $row = $this->database->connect()->fetchFirst(query('discovery_runs')->select('configuration')->where('id', $id));
        if ($row === null) {
            throw new InvalidArgumentException('Discovery run not found.');
        }

        $snapshot = json_decode($row['configuration'], true, flags: JSON_THROW_ON_ERROR);
        if (! is_array($snapshot)) {
            throw new RuntimeException('Malformed saved discovery configuration.');
        }

        /** @var array{id: string, kind: string, component: string, settings: array<string, mixed>, intent?: string, refresh_state?: ?string} $snapshot */
        return $snapshot;
    }

    /**
     * Save the files we found and our scan position in the same database transaction.
     *
     * After a crash, we can resume without losing or duplicating a batch. Reject a
     * batch if the run has finished or its saved position has changed. Any SQL error
     * rolls back the whole batch. A repeated source ID updates the existing record.
     *
     * @param (Closure(): bool)|null $cancelled
     */
    public function commit(string $id, ?string $expected, DiscoveryBatch $batch, ?AssignmentContext $context = null, ?Closure $cancelled = null): void
    {
        $database = $this->database->connect();
        $this->mutate($context, function () use ($database, $id, $expected, $batch, $context, $cancelled): void {
            $row = $database->fetchFirst(
                new Query("SELECT input_id, status, continuation, configuration->>'component' AS component FROM discovery_runs WHERE id = ? FOR UPDATE", [$id]),
            );
            $external = ($row['component'] ?? null) === 'external';
            if ($row === null || $row['status'] !== 'running' || $this->position($row['continuation'], $external) !== $expected) {
                throw new RuntimeException('Discovery batch no longer belongs to the active checkpoint.');
            }

            if ($external && $context === null) {
                throw new RuntimeException('External discovery requires an Operations Attempt.');
            }

            foreach ($batch->items as $item) {
                if (str_contains($item->id, "\0")) {
                    throw new RuntimeException('A discovery source ID cannot be stored with a NUL byte.');
                }

                $database->execute(new Query(
                    'INSERT INTO source_associations (input_id, source_id, first_run, last_run) VALUES (?, ?, ?, ?)
                    ON CONFLICT (input_id, source_id) DO UPDATE SET last_run = EXCLUDED.last_run',
                    [$row['input_id'], $item->id, $id, $id],
                ));
                $database->execute(new Query(
                    'INSERT INTO discovery_items (run_id, source_id, item) VALUES (?, ?, ?)
                    ON CONFLICT (run_id, source_id) DO UPDATE SET item = EXCLUDED.item',
                    [$id, $item->id, json_encode($item, JSON_THROW_ON_ERROR)],
                ));
            }

            $coverage = $batch->progress['finished'] ?? null;
            $position = $batch->progress['more'] ?? null;
            if ($external && $coverage !== null && $coverage['kind'] === 'exhaustive') {
                $baseline = $coverage['refresh_state'] ?? null;
                $database->execute(
                    query('configurations')
                        ->update(discovery_refresh_state: $baseline === null ? null : json_encode($baseline, JSON_THROW_ON_ERROR))
                        ->where('id', $row['input_id']),
                );
            }

            $database->execute(new Query(
                'UPDATE discovery_runs SET status = ?, continuation = ?, coverage = ?, batches = batches + 1, error = NULL WHERE id = ?',
                [
                    $coverage === null ? 'running' : 'finished',
                    $external && $position !== null ? json_encode($position, JSON_THROW_ON_ERROR) : $position,
                    $coverage === null ? null : json_encode($coverage, JSON_THROW_ON_ERROR),
                    $id,
                ],
            ));
            if ($cancelled !== null && $cancelled()) {
                throw new RuntimeException('Plugin invocation was cancelled before batch acceptance.');
            }
        });
    }

    /**
     * Save the error for retry without changing the last successfully saved scan position.
     */
    public function fail(string $id, string $message, ?AssignmentContext $context = null): void
    {
        $this->mutate($context, function () use ($id, $message): void {
            $this->database->connect()->execute(query('discovery_runs')->update(error: $message)->where('id', $id)->where('status', 'running'));
        });
    }

    /**
     * Read run status and its file count in one query so they describe the same saved state.
     */
    public function read(string $id): array
    {
        if (! Uuid::isValid($id)) {
            throw new InvalidArgumentException('A valid discovery run UUID is required.');
        }

        $row = $this->database
            ->connect()
            ->fetchFirst(new Query(
                "SELECT r.id, r.input_id, r.status, r.continuation, r.coverage, r.batches, r.error, r.configuration->>'component' AS component,
            (SELECT count(*) FROM discovery_items i WHERE i.run_id = r.id) AS discovered_count
            FROM discovery_runs r WHERE r.id = ?",
                [$id],
            ));
        if ($row === null) {
            throw new InvalidArgumentException('Discovery run not found.');
        }

        if ($row['coverage'] !== null) {
            $coverage = json_decode($row['coverage'], true, flags: JSON_THROW_ON_ERROR);
            if (! is_array($coverage)) {
                throw new RuntimeException('Malformed persisted discovery record.');
            }

            $row['coverage'] = $coverage;
        }

        $row['batches'] = (int) $row['batches'];
        $row['discovered_count'] = (int) $row['discovered_count'];
        $row['continuation'] = $this->position($row['continuation'], $row['component'] === 'external');
        unset($row['component']);

        return $row;
    }

    /**
     * Decode external opaque text without changing legacy Filesystem positions.
     *
     * JSON string storage preserves NUL and distinguishes an empty string from no position.
     */
    private function position(?string $value, bool $external): ?string
    {
        return $external && $value !== null ? ExternalInputWire::text(json_decode($value, flags: JSON_THROW_ON_ERROR)) : $value;
    }

    /**
     * Use the Attempt fence as the transaction owner for worker writes.
     *
     * The legacy synchronous Filesystem scan still owns its short local transactions.
     *
     * @param Closure(): void $work
     */
    private function mutate(?AssignmentContext $context, Closure $work): void
    {
        if ($context === null) {
            $this->database->transaction($work);
        } else {
            $this->authority->protect($context, $work);
        }
    }

    /**
     * Read one exact saved source observation without scanning any other discovery or source file.
     */
    public function item(string $run, string $source): array
    {
        $row = $this->database->connect()->fetchFirst(query('discovery_items')->select('item')->where('run_id', $run)->where('source_id', $source));
        if ($row === null) {
            throw new InvalidArgumentException('Discovered source not found in this run.');
        }

        $item = json_decode($row['item'], true, flags: JSON_THROW_ON_ERROR);
        if (! is_array($item)) {
            throw new RuntimeException('Malformed persisted observation.');
        }

        return $item;
    }

    /**
     * Read one page of saved files without opening the source directory.
     */
    public function items(string $id, string $after, int $limit): array
    {
        if ($limit < 1) {
            throw new InvalidArgumentException('A positive discovery page limit is required.');
        }

        $this->read($id);
        /** @var list<array{source_id: string, item: string}> $rows */
        $rows = $this->database
            ->connect()
            ->fetch(
                query('discovery_items')
                    ->select('source_id', 'item')
                    ->where('run_id', $id)
                    ->whereRaw('source_id > ?', $after)
                    ->orderBy('source_id')
                    ->limit($limit),
            );

        return [
            'items' => array_map(static function (array $row): array {
                $item = json_decode($row['item'], true, flags: JSON_THROW_ON_ERROR);
                if (! is_array($item)) {
                    throw new RuntimeException('Malformed persisted discovery record.');
                }

                return $item;
            }, $rows),
            'next' => count($rows) === $limit ? $rows[$limit - 1]['source_id'] : null,
        ];
    }
}
