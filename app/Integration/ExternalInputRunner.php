<?php

declare(strict_types=1);

namespace App\Integration;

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
            $this->record($hello, ['protocol', 'kind', 'id', 'method', 'params']);
            $params = $this->record($hello->params, ['min', 'max', 'max-frame-bytes']);
            $maximum = $params->{'max-frame-bytes'};
            if (
                $hello->protocol !== 1
                || $hello->kind !== 'request'
                || $hello->method !== 'hello'
                || ! is_string($hello->id)
                || $hello->id === ''
                || $params->min !== 1
                || $params->max !== 1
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
            $params = ['source' => ['reference' => $reference, 'values' => []]];
            if ($operation === 'resolve') {
                $params['credentials'] = [];
            }

            $this->write(
                $input,
                ['protocol' => 1, 'kind' => 'request', 'id' => 'input', 'invocation' => $invocation, 'method' => 'stashd:plugin/input-plugin.' . $operation, 'params' => $params],
                $maximum,
                $budget,
            );
            $callbacks = [];
            for ($callbackCount = 0; $callbackCount <= 100; $callbackCount++) {
                $frame = $this->read($output, self::MAX_FRAME, $budget);
                if (($frame->protocol ?? null) !== 1 || ($frame->invocation ?? null) !== $invocation) {
                    throw new RuntimeException('Unexpected RPC invocation.');
                }

                if (($frame->kind ?? null) === 'response') {
                    break;
                }

                $this->record($frame, ['protocol', 'kind', 'id', 'invocation', 'method', 'params']);
                if (
                    $operation !== 'resolve'
                    || $frame->kind !== 'request'
                    || $frame->method !== 'stashd:plugin/logging-host.log'
                    || ! is_string($frame->id)
                    || $frame->id === ''
                    || $frame->id === 'input'
                    || isset($callbacks[$frame->id])
                    || $callbackCount === 100
                ) {
                    throw new RuntimeException('Unexpected or excessive RPC capability call.');
                }

                if (! is_string($this->record($frame->params, ['message'])->message)) {
                    throw new RuntimeException('Invalid RPC diagnostic.');
                }

                $callbacks[$frame->id] = true;
                $this->logger->info('External Input reported a diagnostic.', ['invocation' => $invocation, 'revision' => $revision]);
                $this->write($input, ['protocol' => 1, 'kind' => 'response', 'id' => $frame->id, 'invocation' => $invocation, 'result' => null], $maximum, $budget);
            }

            $this->record($frame, ['protocol', 'kind', 'id', 'invocation', 'result']);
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
     * Require precisely the named members before interpreting a wire record.
     *
     * @param list<string> $fields
     */
    private function record(mixed $value, array $fields): stdClass
    {
        if (! $value instanceof stdClass || count(get_object_vars($value)) !== count($fields) || array_diff($fields, array_keys(get_object_vars($value))) !== []) {
            throw new RuntimeException('Invalid RPC record.');
        }

        return $value;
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
            $result = $this->record($value, ['error']);
            $error = $this->record($result->error, ['tag', 'value']);
            $detail = $this->record($error->value, ['message', 'retryable']);
            if (
                ! in_array(
                    $error->tag,
                    ['unsupported', 'not-found', 'credential-denied', 'credential-unavailable', 'authentication', 'rate-limited', 'unavailable', 'invalid-data', 'failed'],
                    true,
                )
                || ! is_string($detail->message)
                || ! is_bool($detail->retryable)
            ) {
                throw new RuntimeException('Invalid Input resolution error.');
            }

            return $result;
        }

        $result = $this->record($value, ['ok']);
        $input = $this->record($result->ok, ['id', 'canonical-reference', 'estimated-item-count', 'size-bytes', 'size-estimated', 'metadata']);
        $count = $input->{'estimated-item-count'};
        $size = $input->{'size-bytes'};
        if (
            ! is_string($input->id)
            || $input->{'canonical-reference'} !== null && ! is_string($input->{'canonical-reference'})
            || $count !== null && (! is_int($count) || $count < 0 || $count > 4_294_967_295)
            || $size !== null
            && (! is_string($size) || preg_match('/\\A(?:0|[1-9][0-9]{0,19})\\z/', $size) !== 1 || strlen($size) === 20 && strcmp($size, '18446744073709551615') > 0)
            || ! is_bool($input->{'size-estimated'})
            || $size === null && $input->{'size-estimated'} === true
            || ! is_array($input->metadata)
        ) {
            throw new RuntimeException('Invalid resolved Input.');
        }

        foreach ($input->metadata as $facet) {
            $facet = $this->record($facet, ['schema', 'json']);
            if (! is_string($facet->schema) || $facet->schema === '' || ! is_string($facet->json)) {
                throw new RuntimeException('Invalid resolved Input metadata.');
            }

            PluginJson::validateObject($facet->json);
        }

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
            $ready = stream_select($reads, $writes, $except, intdiv($remaining, 1_000_000_000), intdiv($remaining % 1_000_000_000, 1000));
            if ($ready === false) {
                throw new RuntimeException('Plugin transport was interrupted.');
            }
        } while ($ready === 0);
    }
}
