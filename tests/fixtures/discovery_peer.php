#!/usr/bin/env php
<?php

declare(strict_types=1);

function receive(): array
{
    $size = unpack('Nlength', stream_get_contents(STDIN, 4))['length'];
    return json_decode(stream_get_contents(STDIN, $size), true, flags: JSON_THROW_ON_ERROR);
}

function send(array $value): void
{
    $body = json_encode($value, JSON_THROW_ON_ERROR);
    fwrite(STDOUT, pack('N', strlen($body)) . $body);
    fflush(STDOUT);
}

function need(bool $value): void
{
    if (!$value) {
        exit(2);
    }
}

send(['protocol' => 1, 'kind' => 'request', 'id' => 'hello', 'method' => 'hello',
     'params' => ['min' => 1, 'max' => 1, 'max-frame-bytes' => 4096]]);
receive();
$call = receive();
$params = $call['params'];
$header = ['protocol' => 1, 'invocation' => $call['invocation']];

$reply = function (mixed $value) use ($header, $call): void {
    send($header + ['kind' => 'response', 'id' => $call['id'], 'result' => $value]);
};

switch ($call['method']) {
    case 'stashd:plugin/input-plugin.can-resolve':
        if ($params['source']['reference'] === 'capacity-survivor') {
            $descendant = pcntl_fork();
            need($descendant >= 0);
            sleep(45);
            exit;
        }
        $reply(true);
        exit;
    case 'stashd:plugin/input-plugin.resolve':
        $reply(['ok' => ['id' => $params['source']['reference'], 'canonical-reference' => null,
            'estimated-item-count' => null, 'size-bytes' => null, 'size-estimated' => false, 'metadata' => []]]);
        exit;
    case 'stashd:plugin/input-plugin.discover':
    case 'stashd:plugin/input-plugin.acquire':
        break;
    default:
        exit(2);
}

$message = function (string $method, array $params) use ($header): array {
    static $id = 0;
    ++$id;
    $correlation = $id === 1 ? str_repeat('opaque:', 200) : (string) $id;
    send($header + ['kind' => 'request', 'id' => $correlation, 'method' => 'stashd:plugin/' . $method,
         'params' => (object) $params]);
    $response = receive();
    need($response['invocation'] === $header['invocation'] && $response['id'] === $correlation);
    return $response;
};
$variant = fn (string $tag, mixed $value) => ['tag' => $tag, 'value' => $value];
if ($call['method'] === 'stashd:plugin/input-plugin.acquire') {
    $mode = $params['item']['id'];
    need($params['item']['reference'] === "acquisition\0" && $params['options'] === ['options' => [], 'credentials' => []]);
    $io = fn (string $method, array $args) => $message("io-host.$method", $args)['result'];
    $drop = fn (array $resource) => $message('rpc.resource-drop', ['resource' => $resource])['result'];
    $area = $io('open-staging-area', []);
    $evidence = [['schema' => 'fixture', 'json' => '{"captured":false}']];
    $writer = $io('staging-area.create', ['self' => $area, 'media-type' => 'application/octet-stream',
        'metadata' => $evidence])['ok'];
    need($io('staged-writer.write', ['self' => $writer, 'bytes' => [0, 255, 128, 65]]) === ['ok' => null]);
    if ($mode === 'acq-paced') {
        $chunk = array_fill(0, 16384, 65);
        for ($i = 0; $i < 20; ++$i) {
            usleep(550000);
            need($io('staged-writer.write', ['self' => $writer, 'bytes' => $chunk]) === ['ok' => null]);
        }
        $staged = $io('staged-writer.finish', ['self' => $writer])['ok'];
        $reply(['ok' => ['artifacts' => [$staged], 'outcome' => 'complete']]);
        exit;
    }
    if ($mode === 'acq-invalid-byte') {
        $io('staged-writer.write', ['self' => $writer, 'bytes' => [0, 256]]);
        exit(3);
    }
    if ($mode === 'acq-quota') {
        // Chunks fit the advertised frame. Exhaust the separate invocation
        // storage allowance and verify the failed writer stays unfinalizable.
        $chunk = array_fill(0, 250000, 0);
        for ($i = 0; $i < 67; ++$i) {
            need($io('staged-writer.write', ['self' => $writer, 'bytes' => $chunk]) === ['ok' => null]);
        }
        need($io('staged-writer.write', ['self' => $writer, 'bytes' => $chunk]) === ['error' => 'denied']);
        need($io('staged-writer.write', ['self' => $writer, 'bytes' => [0]])['error']['tag'] === 'failed');
        need($io('staged-writer.finish', ['self' => $writer])['error']['tag'] === 'failed');
        need($drop($writer) === null);
        $reply(['error' => $variant('invalid-data', ['retryable' => false, 'message' => 'quota reached'])]);
        exit;
    }
    if ($mode === 'acq-large') {
        need($io('staged-writer.write', ['self' => $writer, 'bytes' => array_fill(0, 200000, 255)]) === ['ok' => null]);
    }
    $receipt = $io('staged-writer.finish', ['self' => $writer])['ok'];
    need($receipt['size-bytes'] === ($mode === 'acq-large' ? '200004' : '4'));
    need($io('staged-writer.finish', ['self' => $writer])['error']['tag'] === 'failed');
    need($io('staged-writer.write', ['self' => $writer, 'bytes' => [1]])['error']['tag'] === 'failed');
    need($drop($writer) === null);
    if ($mode === 'acq-dropped') {
        $io('staged-writer.finish', ['self' => $writer]);
        exit(3);
    }
    $open = fn (array $artifact, string $offset, ?string $length) => $io(
        'open-staged-artifact', ['artifact' => $artifact, 'offset' => $offset, 'length' => $length],
    );
    need($open(array_replace($receipt, ['reference' => 'unknown']), '99', null) === ['error' => 'missing']);
    need($open(array_replace($receipt, ['media-type' => null]), '99', null) === ['error' => 'denied']);
    need($open($receipt, '999999', null) === ['error' => 'denied']);
    $range = $open($receipt, '1', '2')['ok'];
    need($io('byte-stream.read', ['self' => $range]) === ['ok' => [255, 128]]);
    need($io('byte-stream.read', ['self' => $range]) === ['ok' => null]);
    need($io('byte-stream.read', ['self' => $range]) === ['ok' => null]);
    need($drop($range) === null);
    $range = $open($receipt, '3', '18446744073709551615')['ok'];
    $expected = $mode === 'acq-large' ? 200001 : 1;
    $read = 0;
    do {
        $chunk = $io('byte-stream.read', ['self' => $range])['ok'];
        if ($chunk !== null) {
            need(count($chunk) > 0 && $chunk[0] === ($read === 0 ? 65 : 255));
            $read += count($chunk);
        }
    } while ($chunk !== null);
    need($read === $expected);
    need($drop($range) === null);
    if ($mode === 'acq-multiple') {
        $second = $io('staging-area.create', [
            'self' => $area, 'media-type' => null, 'metadata' => [],
        ])['ok'];
        need($io('staged-writer.write', ['self' => $second, 'bytes' => [2, 3]]) === ['ok' => null]);
        $other = $io('staged-writer.finish', ['self' => $second])['ok'];
        need($drop($second) === null);
    }
    need($drop($area) === null);
    $partial = $variant('partial', [['disposition' => 'unknown',
        'diagnostic' => ['message' => "Known gap\0", 'evidence' => $evidence]]]);
    $result = match ($mode) {
        'acq-forged' => ['ok' => ['artifacts' => [array_replace($receipt, ['size-bytes' => '1'])], 'outcome' => 'complete']],
        'acq-unknown' => ['ok' => ['artifacts' => [$receipt, array_replace($receipt, ['reference' => 'unknown'])], 'outcome' => 'complete']],
        'acq-duplicate' => ['ok' => ['artifacts' => [$receipt, $receipt], 'outcome' => 'complete']],
        'acq-empty-deficiencies' => ['ok' => ['artifacts' => [$receipt], 'outcome' => $variant('partial', [])]],
        'acq-error' => ['error' => $variant('failed', ['retryable' => false, 'message' => 'Staged bytes not returned'])],
        'acq-partial' => ['ok' => ['artifacts' => [$receipt], 'outcome' => $partial]],
        'acq-partial-empty' => ['ok' => ['artifacts' => [], 'outcome' => $partial]],
        'acq-complete-empty' => ['ok' => ['artifacts' => [], 'outcome' => 'complete']],
        'acq-multiple' => ['ok' => ['artifacts' => [$receipt, $other], 'outcome' => 'complete']],
        default => ['ok' => ['artifacts' => [$receipt], 'outcome' => 'complete']],
    };
    $reply($result);
    exit;
}
$commit = fn (array $items, array $progress) => $message(
    'input-host.commit-discovery-batch', ['batch' => ['items' => $items, 'progress' => $progress]],
)['result'];
$finish = fn (array $value) => $variant('finished', $value);
$item = ['id' => str_repeat('α', 1800) . "\0item", 'reference' => "reference\0", 'source' => [
    'reference' => null, 'values' => [['key' => 'number', 'value' => $variant('number', '-9223372036854775808')]],
], 'size-bytes' => '18446744073709551615', 'size-estimated' => false, 'metadata' => []];
$request = $params['request'];
$mode = $request['input-id'];
need($request['options'] === [] && $params['credentials'] === []);

if ($mode === 'over-limit') {
    $items = array_map(fn ($id) => array_replace($item, ['id' => (string) $id]), range(0, $request['maximum-items-per-batch']));
    need($commit($items, $finish($variant('exhaustive', null))) === ['error' => 'rejected']);
} elseif ($mode === 'invalid-partial') {
    $commit([$item], $finish($variant('partial', [])));
} elseif ($mode === 'lost-terminal') {
    send($header + ['kind' => 'request', 'id' => 'terminal', 'method' => 'stashd:plugin/input-host.commit-discovery-batch',
        'params' => ['batch' => ['items' => [$item], 'progress' => $finish($variant('exhaustive', null))]]]);
    exit; // No process remains to receive the acknowledgment.
} elseif (str_starts_with($mode, 'acq-')) {
    $row = array_replace($item, ['id' => $mode, 'reference' => "acquisition\0"]);
    need($commit([$row], $finish($variant('exhaustive', null))) === ['ok' => null]);
} elseif ($mode === 'distinct-work' || $mode === 'independent-work') {
    need($request['refresh-state'] === null);
    $intent = $request['intent'];
    need($commit([array_replace($item, ['id' => $intent])], $finish($variant('exhaustive', ['value' => $intent]))) === ['ok' => null]);
} elseif ($mode === 'retry-budget') {
    $page = (int) ($request['continuation']['value'] ?? '0') + 1;
    $row = array_replace($item, ['id' => 'page-' . $page]);
    if ($page <= 4) {
        need($commit([$row], $variant('more', ['value' => (string) $page])) === ['ok' => null]);
        $reply(['error' => $variant('unavailable', ['message' => 'fixture raw diagnostic', 'retryable' => true])]);
        exit;
    }
    need($commit([$row], $finish($variant('exhaustive', null))) === ['ok' => null]);
} elseif ($mode === 'cancel-live') {
    need($commit([$item], $variant('more', ['value' => 'last-acknowledged'])) === ['ok' => null]);
    $descendant = proc_open(['/usr/bin/sleep', '67'], [
        0 => ['file', '/dev/null', 'r'], 1 => ['file', '/dev/null', 'w'], 2 => ['file', '/dev/null', 'w'],
    ], $pipes);
    need(is_resource($descendant));
    proc_close($descendant);
} elseif ($mode === 'capacity-live') {
    need($commit([$item], $variant('more', ['value' => 'capacity-ready'])) === ['ok' => null]);
    $children = [];
    for ($i = 0; $i < 12; ++$i) {
        $child = @proc_open(['/usr/bin/sleep', '67'], [
            0 => ['file', '/dev/null', 'r'], 1 => ['file', '/dev/null', 'w'], 2 => ['file', '/dev/null', 'w'],
        ], $pipes);
        if (is_resource($child)) {
            $children[] = $child;
        }
    }
    sleep(19);
} elseif ($mode === 'refresh') {
    $baseline = $request['refresh-state']['value'] ?? null;
    $message('progress-host.report-progress', ['progress' => ['stage' => 'discovering', 'fraction' => null]]);
    if ($request['intent'] === 'complete') {
        need($request['continuation'] === null && $baseline === null);
        need($commit([$item], $finish($variant('exhaustive', ['value' => "\0baselineλ"]))) === ['ok' => null]);
        need($commit([array_replace($item, ['id' => 'after-terminal'])], $finish($variant('exhaustive', null))) === ['error' => 'rejected']);
    } else {
        need($baseline === "\0baselineλ");
        $diagnostic = ['message' => 'Known gap', 'evidence' => [['schema' => 'fixture', 'json' => '{"gap":true}']]];
        need($commit([$item], $finish($variant('partial', [['disposition' => 'unknown', 'diagnostic' => $diagnostic]]))) === ['ok' => null]);
    }
}
$reply(['ok' => null]);
