<?php

declare(strict_types=1);

namespace App\Integration;

use App\Integration\DTO\DiscoveryRequest;
use Closure;
use RuntimeException;
use stdClass;
use Tempest\Log\Logger;

/**
 * Run the credentialless Input lifecycle in a fresh, isolated RPC v1 subprocess.
 */
final readonly class ExternalInputRunner
{
    private const int MAX_FRAME = 1_048_576;

    /**
     * Use the installed revision registry and the existing application logger.
     */
    public function __construct(
        private PluginPackages $packages,
        private Logger $logger,
    ) {}

    /**
     * Probe or resolve an opaque source without host grants. Cancellation, like
     * timeout, closes the channel and terminates this invocation's sandbox.
     *
     * @param (Closure(): bool)|null $cancelled
     * @return array{revision: string, invocation: string, result: bool|stdClass}
     */
    public function invoke(string $plugin, string $revision, string $component, string $operation, string $reference, float $timeout = 10, ?Closure $cancelled = null): array
    {
        if (! in_array($operation, ['can-resolve', 'resolve'], true) || ! is_finite($timeout) || $timeout <= 0 || $timeout > 60) {
            throw new RuntimeException('Expected can-resolve or resolve and a timeout in (0, 60] seconds.');
        }

        $params = ['source' => ['reference' => $reference, 'values' => []]];
        if ($operation === 'resolve') {
            $params['credentials'] = [];
        }

        return $this->run($plugin, $revision, $component, $operation, $params, $timeout, $cancelled);
    }

    /**
     * Deliver discoveries to a caller that saves each batch before this runner replies.
     *
     * The caller owns the run and decides its outcome from stored progress on any failure.
     *
     * @param Closure(array): void $commit
     * @param Closure(): bool $cancelled
     */
    public function discover(
        string $plugin,
        string $revision,
        string $component,
        DiscoveryRequest $request,
        Closure $commit,
        Closure $cancelled,
    ): void {
        $result = $this->run(
            $plugin,
            $revision,
            $component,
            'discover',
            [
                'request' => [
                    'input-id' => $request->input_id,
                    'intent' => $request->intent,
                    'options' => [],
                    'continuation' => $request->continuation === null ? null : ['value' => $request->continuation],
                    'refresh-state' => $request->refresh_state === null ? null : ['value' => $request->refresh_state],
                    'maximum-items-per-batch' => $request->maximum_items_per_batch,
                ],
                'credentials' => [],
            ],
            60,
            $cancelled,
            $commit,
            $request->maximum_items_per_batch,
        )['result'];
        if ($result instanceof stdClass && isset($result->error)) {
            $error = ExternalInputWire::record($result->error, ['tag', 'value']);
            $detail = ExternalInputWire::record($error->value, ['message', 'retryable']);
            throw new RuntimeException(
                'External discovery returned ' . ExternalInputWire::text($error->tag) . ' (plugin retryable: ' . ($detail->retryable === true ? 'yes' : 'no') . ').',
            );
        }
    }

    /**
     * Run one correlated lifecycle request and service only its allowed callbacks.
     *
     * @param array<string, mixed> $params
     * @param (Closure(): bool)|null $cancelled
     * @param (Closure(array): void)|null $commit
     * @return array{revision: string, invocation: string, result: bool|stdClass}
     */
    private function run(
        string $plugin,
        string $revision,
        string $component,
        string $operation,
        array $params,
        float $timeout,
        ?Closure $cancelled,
        ?Closure $commit = null,
        int $batchLimit = 0,
    ): array {
        $installed = $this->packages->input($plugin, $revision, $component);
        $argv = [
            '/usr/bin/python3',
            '-I',
            '-S',
            '-c',
            // Bubblewrap preserves inherited descriptors, including host sockets and file handles.
            <<<'PYTHON'
            import os, sys
            for name in os.listdir('/proc/self/fd'):
                fd = int(name)
                if fd > 2:
                    os.closerange(fd, fd + 1)
            os.execv(sys.argv[1], sys.argv[1:])
            PYTHON,
            '/usr/bin/prlimit',
            '--as=536870912',
            '--cpu=60',
            '--fsize=16777216',
            '--nofile=64',
            '--core=0',
            '--',
            '/usr/bin/bwrap',
            '--unshare-all',
            '--unshare-user',
            '--disable-userns',
            '--cap-drop',
            'ALL',
            '--new-session',
            '--die-with-parent',
            '--clearenv',
            '--ro-bind',
            '/usr',
            '/usr',
            '--ro-bind',
            '/bin',
            '/bin',
            '--ro-bind',
            '/lib',
            '/lib',
        ];
        if (is_dir('/lib64')) {
            array_push($argv, '--ro-bind', '/lib64', '/lib64');
        }

        array_push(
            $argv,
            '--dev',
            '/dev',
            '--size',
            '16777216',
            '--tmpfs',
            '/tmp',
            '--ro-bind',
            $installed['root'],
            '/plugin',
            '--chdir',
            '/plugin',
            '--setenv',
            'PATH',
            '/usr/bin:/bin',
            '--setenv',
            'HOME',
            '/tmp',
            '--setenv',
            'PHP_INI_SCAN_DIR',
            '',
            '--',
            '/plugin/' . $installed['executable'],
        );
        $invocation = bin2hex(random_bytes(16));
        $pipes = [];
        $process = proc_open($argv, [0 => ['pipe', 'r'], 1 => ['pipe', 'w'], 2 => ['file', '/dev/null', 'w']], $pipes, env_vars: []);
        if ($process === false) {
            throw new RuntimeException('Could not launch the plugin sandbox.');
        }

        try {
            $input = $pipes[0] ?? throw new RuntimeException('Plugin RPC stdin is unavailable.');
            $output = $pipes[1] ?? throw new RuntimeException('Plugin RPC stdout is unavailable.');
            stream_set_blocking($input, false);
            stream_set_blocking($output, false);
            $deadline = (int) hrtime(true) + (int) ($timeout * 1_000_000_000);
            $budget = static function () use ($deadline, $cancelled): int {
                if ($cancelled !== null && $cancelled()) {
                    throw new RuntimeException('Plugin invocation was cancelled.');
                }

                $remaining = $deadline - (int) hrtime(true);
                if ($remaining <= 0) {
                    throw new RuntimeException('Plugin invocation timed out.');
                }

                return $cancelled === null ? $remaining : min($remaining, 100_000_000);
            };
            $hello = $this->read($output, 4096, $budget);
            ExternalInputWire::record($hello, ['protocol', 'kind', 'id', 'method', 'params']);
            $negotiation = ExternalInputWire::record($hello->params, ['min', 'max', 'max-frame-bytes']);
            $maximum = $negotiation->{'max-frame-bytes'};
            if (
                $hello->protocol !== 1
                || $hello->kind !== 'request'
                || $hello->method !== 'hello'
                || ! is_string($hello->id)
                || $hello->id === ''
                || $negotiation->min !== 1
                || $negotiation->max !== 1
                || ! is_int($maximum)
                || $maximum < 4096
                || $maximum > 4_294_967_295
            ) {
                throw new RuntimeException('Invalid RPC hello.');
            }

            $this->write(
                $input,
                ['protocol' => 1, 'kind' => 'response', 'id' => $hello->id, 'result' => ['protocol' => 1, 'min' => 1, 'max' => 1, 'max-frame-bytes' => self::MAX_FRAME]],
                4096,
                $budget,
            );
            $this->write(
                $input,
                ['protocol' => 1, 'kind' => 'request', 'id' => 'input', 'invocation' => $invocation, 'method' => 'stashd:plugin/input-plugin.' . $operation, 'params' => $params],
                $maximum,
                $budget,
            );
            $callbacks = [];
            $diagnostics = 0;
            $finished = false;
            $callbackLimit = $commit === null ? 100 : 1000;
            while (true) {
                $frame = $this->read($output, self::MAX_FRAME, $budget);
                if (($frame->protocol ?? null) !== 1 || ($frame->invocation ?? null) !== $invocation) {
                    throw new RuntimeException('Unexpected RPC invocation.');
                }

                if (($frame->kind ?? null) === 'response') {
                    break;
                }

                ExternalInputWire::record($frame, ['protocol', 'kind', 'id', 'invocation', 'method', 'params']);
                if (
                    $operation === 'can-resolve'
                    || $frame->kind !== 'request'
                    || ! is_string($frame->id)
                    || $frame->id === ''
                    || $frame->id === 'input'
                    || count($callbacks) === $callbackLimit
                ) {
                    throw new RuntimeException('Unexpected or excessive RPC capability call.');
                }

                $callback = hash('sha256', $frame->id);
                if (isset($callbacks[$callback])) {
                    throw new RuntimeException('Repeated RPC capability request.');
                }

                $callbacks[$callback] = true;
                $budget();
                $failure = null;
                $reply = null;
                if ($commit !== null && $frame->method === 'stashd:plugin/input-host.commit-discovery-batch') {
                    $batch = ExternalInputWire::record($frame->params, ['batch'])->batch;
                    $count = ExternalInputWire::batchCount($batch);
                    if ($finished === true || $count > $batchLimit) {
                        $failure = new RuntimeException('Discovery batch is outside the active run or exceeds the host limit.');
                        $reply = ['error' => 'rejected'];
                    } else {
                        $batch = ExternalInputWire::batch($batch);
                        // If storage throws, close the channel without claiming an outcome.
                        $commit($batch);
                        $finished = isset($batch['progress']['finished']);
                        $reply = ['ok' => null];
                    }
                } else {
                    if ($finished === true || ++$diagnostics > 100) {
                        throw new RuntimeException('Unexpected or excessive RPC capability call.');
                    }

                    $this->diagnostic($operation, $frame, $invocation, $revision);
                }

                $this->write($input, ['protocol' => 1, 'kind' => 'response', 'id' => $frame->id, 'invocation' => $invocation, 'result' => $reply], $maximum, $budget);
                if ($failure !== null) {
                    throw $failure;
                }
            }

            ExternalInputWire::record($frame, ['protocol', 'kind', 'id', 'invocation', 'result']);
            if ($frame->id !== 'input') {
                throw new RuntimeException('Unmatched RPC response.');
            }

            return ['revision' => $revision, 'invocation' => $invocation, 'result' => $this->result($operation, $frame->result)];
        } finally {
            foreach ($pipes as $pipe) {
                fclose($pipe);
            }

            // Killing the namespace supervisor also stops descendants. Never wait on an untrusted process.
            proc_terminate($process, 9);
            proc_close($process);
        }
    }

    /**
     * Validate the supported diagnostic callbacks without trusting plugin text in host logs.
     */
    private function diagnostic(string $operation, stdClass $frame, string $invocation, string $revision): void
    {
        if ($frame->method === 'stashd:plugin/logging-host.log') {
            ExternalInputWire::text(ExternalInputWire::record($frame->params, ['message'])->message);
            $this->logger->info('External Input reported a diagnostic.', ['invocation' => $invocation, 'revision' => $revision]);

            return;
        }

        if ($operation === 'discover' && $frame->method === 'stashd:plugin/progress-host.report-progress') {
            $progress = ExternalInputWire::record(ExternalInputWire::record($frame->params, ['progress'])->progress, ['stage', 'fraction']);
            ExternalInputWire::text($progress->stage);
            $fraction = $progress->fraction;
            if ($fraction !== null && (! is_int($fraction) && ! is_float($fraction) || ! is_finite($fraction) || $fraction < 0 || $fraction > 1)) {
                throw new RuntimeException('Invalid RPC progress fraction.');
            }

            $this->logger->info('External Input reported discovery progress.', ['invocation' => $invocation, 'revision' => $revision, 'fraction' => $fraction]);

            return;
        }

        throw new RuntimeException('Unexpected or excessive RPC capability call.');
    }

    /**
     * Validate the exact WIT result shape without coercing unsigned integers or metadata.
     */
    private function result(string $operation, mixed $value): bool|stdClass
    {
        if ($operation === 'can-resolve') {
            return is_bool($value) ? $value : throw new RuntimeException('Invalid Input probe result.');
        }

        if ($value instanceof stdClass && property_exists($value, 'error')) {
            $result = ExternalInputWire::record($value, ['error']);
            $error = ExternalInputWire::record($result->error, ['tag', 'value']);
            $detail = ExternalInputWire::record($error->value, ['message', 'retryable']);
            if (
                ! in_array(
                    $error->tag,
                    ['unsupported', 'not-found', 'credential-denied', 'credential-unavailable', 'authentication', 'rate-limited', 'unavailable', 'invalid-data', 'failed'],
                    true,
                )
                || ! is_string($detail->message)
                || ! is_bool($detail->retryable)
            ) {
                throw new RuntimeException('Invalid Input lifecycle error.');
            }

            return $result;
        }

        $result = ExternalInputWire::record($value, ['ok']);
        if ($operation === 'discover') {
            if ($result->ok !== null) {
                throw new RuntimeException('Invalid RPC discovery lifecycle success.');
            }

            return $result;
        }

        $input = ExternalInputWire::record($result->ok, ['id', 'canonical-reference', 'estimated-item-count', 'size-bytes', 'size-estimated', 'metadata']);
        $count = $input->{'estimated-item-count'};
        $size = $input->{'size-bytes'};
        if (
            ! is_string($input->id)
            || $input->{'canonical-reference'} !== null && ! is_string($input->{'canonical-reference'})
            || $count !== null && (! is_int($count) || $count < 0 || $count > 4_294_967_295)
            || $size !== null && (! is_string($size) || ! ExternalInputWire::unsigned($size))
            || ! is_bool($input->{'size-estimated'})
            || $size === null && $input->{'size-estimated'} === true
        ) {
            throw new RuntimeException('Invalid resolved Input.');
        }

        ExternalInputWire::metadata($input->metadata);

        return $result;
    }

    /**
     * Read and validate a frame length before allocating its body.
     *
     * @param resource $stream
     * @param Closure(): int $budget
     */
    private function read(mixed $stream, int $maximum, Closure $budget): stdClass
    {
        $header = unpack('Nlength', $this->readBytes($stream, 4, $budget));
        $length = (int) ($header['length'] ?? 0);
        if ($length < 1 || $length > $maximum) {
            throw new RuntimeException('RPC frame exceeds its limit or has zero length.');
        }

        return PluginJson::object($this->readBytes($stream, $length, $budget));
    }

    /**
     * Treat early stdout EOF as a transport failure, including a partial frame.
     *
     * @param resource $stream
     * @param Closure(): int $budget
     */
    private function readBytes(mixed $stream, int $length, Closure $budget): string
    {
        $bytes = '';
        while (strlen($bytes) < $length) {
            $this->wait($stream, $budget, writing: false);
            $chunk = fread($stream, $length - strlen($bytes));
            if ($chunk === false || $chunk === '' && feof($stream)) {
                throw new RuntimeException('Plugin process exited or closed RPC stdout before completing a frame.');
            }

            $bytes .= $chunk;
        }

        return $bytes;
    }

    /**
     * Honor the plugin receive limit and the same deadline used for reads.
     *
     * @param resource $stream
     * @param array<string, mixed> $frame
     * @param Closure(): int $budget
     */
    private function write(mixed $stream, array $frame, int $maximum, Closure $budget): void
    {
        $bytes = json_encode($frame, JSON_THROW_ON_ERROR);
        if (strlen($bytes) > $maximum) {
            throw new RuntimeException('RPC request exceeds the peer receive limit.');
        }

        $bytes = pack('N', strlen($bytes)) . $bytes;
        $offset = 0;
        while ($offset < strlen($bytes)) {
            $this->wait($stream, $budget, writing: true);
            $written = @fwrite($stream, substr($bytes, $offset, 65_536));
            if ($written === false) {
                throw new RuntimeException('Plugin process closed RPC stdin.');
            }

            $offset += $written;
        }
    }

    /**
     * Bound bootstrap and invocation with one monotonic wall-clock deadline.
     *
     * @param resource $stream
     * @param Closure(): int $budget
     */
    private function wait(mixed $stream, Closure $budget, bool $writing): void
    {
        do {
            $remaining = $budget();
            $reads = $writing ? [] : [$stream];
            $writes = $writing ? [$stream] : [];
            $except = null;
            $ready = @stream_select($reads, $writes, $except, intdiv($remaining, 1_000_000_000), intdiv($remaining % 1_000_000_000, 1000));
            if ($ready === false) {
                $budget();
                throw new RuntimeException('Plugin transport was interrupted.');
            }
        } while ($ready === 0);
    }
}
