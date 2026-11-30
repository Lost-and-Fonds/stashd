<?php

namespace App\Integration;

use App\Integration\DTO\DiscoveryRequest;
use App\Operations\DTO\AssignmentContext;
use Closure;
use InvalidArgumentException;
use RuntimeException;
use Throwable;

/**
 * Start or resume an Input scan, validate its output, and ask the store to save it.
 *
 * An unfinished run keeps its original configuration and intent.
 * Its Operations handler links the saved observations to canonical Catalogue identities.
 */
final readonly class DiscoveryCoordinator
{
    private const int BATCH_SIZE = 100;

    /**
     * Connect Input settings, the adapter, batch validation and the discovery store.
     */
    public function __construct(
        private IntegrationConfigurations $configurations,
        private InputDiscovery $input,
        private DiscoveryBatchValidator $batches,
        private DiscoveryStore $store,
        private ExternalInputRunner $external,
    ) {}

    /**
     * Run a legacy manual Filesystem scan or an admitted Operations run.
     *
     * A failure keeps earlier saved batches for retry. Once a finished result is
     * saved, a later adapter error cannot undo it. Only one caller may scan this
     * Input at a time; the database releases its lock when the process exits.
     * A supplied run ID confines Job replay to that exact run and its pinned configuration.
     *
     * @param (Closure(): bool)|null $cancelled
     */
    public function discover(string $inputId, ?string $runId = null, ?AssignmentContext $context = null, ?Closure $cancelled = null): array
    {
        $configured = $this->configurations->read('input', $inputId);
        $inputId = $configured['id'];
        $configuration = $runId === null ? $configured : $this->store->configuration($runId);
        if ($configuration['id'] !== $inputId) {
            throw new InvalidArgumentException('Discovery run belongs to another Input.');
        }

        $external = $configuration['component'] === 'external';
        if ($external && ($runId === null || $context === null)) {
            throw new InvalidArgumentException('External discovery must be admitted through Operations.');
        }

        $this->store->lock($inputId);
        try {
            if (! $external && $configuration['component'] !== 'filesystem') {
                throw new InvalidArgumentException('Input has no registered discovery adapter.');
            }

            if ($runId === null) {
                $run = $this->store->start($configured);
                $id = $run['id'];
            } else {
                $id = $runId;
                $run = $this->store->read($id);
                if ($run['status'] === 'finished') {
                    return $run;
                }

                if (! $external && ($configured['component'] !== $configuration['component'] || $configured['settings'] !== $configuration['settings'])) {
                    throw new RuntimeException('Cannot resume discovery under changed Input configuration.');
                }
            }

            $continuation = $run['continuation'];
            $active = true;
            try {
                $commit = function (array $values) use ($id, &$continuation, &$active, $external, $context, $cancelled): void {
                    if (! $active) {
                        throw new RuntimeException('Discovery acknowledgment is outside its invocation.');
                    }

                    $batch = $this->batches->validate($values, self::BATCH_SIZE, $external);
                    $this->store->commit($id, $continuation, $batch, $context, $external ? $cancelled : null);
                    $continuation = $batch->progress['more'] ?? null;
                };

                $settings = $configuration['settings'];
                if ($external) {
                    $baseline = $configuration['refresh_state'] ?? null;
                    $this->external->discover(
                        $settings['plugin'],
                        $settings['revision'],
                        $settings['component'],
                        new DiscoveryRequest(
                            input_id: $settings['resolved_input_id'],
                            intent: $configuration['intent'] ?? 'complete',
                            options: [],
                            continuation: $continuation,
                            refresh_state: $baseline === null ? null : ExternalInputWire::text(json_decode($baseline, flags: JSON_THROW_ON_ERROR)),
                            maximum_items_per_batch: self::BATCH_SIZE,
                        ),
                        $commit,
                        $cancelled ?? throw new RuntimeException('External discovery requires a cancellation check.'),
                    );
                } else {
                    $this->input->discover(new DiscoveryRequest($inputId, 'complete', $settings, $continuation, null, self::BATCH_SIZE), $commit);
                }

                $result = $this->store->read($id);
                if ($result['status'] !== 'finished') {
                    throw new RuntimeException('Discovery returned without an acknowledged terminal batch.');
                }

                return $result;
            } catch (Throwable $error) {
                $result = $this->store->read($id);
                if ($result['status'] === 'finished') {
                    return $result;
                }

                $this->store->fail($id, $error->getMessage(), $context);
                throw new RuntimeException('Discovery run ' . $id . ' remains resumable: ' . $error->getMessage(), previous: $error);
            } finally {
                $active = false;
            }
        } finally {
            $this->store->unlock($inputId);
        }
    }

    /**
     * Read saved scan status without opening the source directory.
     */
    public function read(string $runId): array
    {
        return $this->store->read($runId);
    }

    /**
     * Read at most one page of saved files.
     *
     * Pass the returned source ID to read the next page; it is not an Item URI.
     */
    public function items(string $runId, string $after = ''): array
    {
        return $this->store->items($runId, $after, self::BATCH_SIZE);
    }
}
