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
    'params' => ['min' => 1, 'max' => 1, 'max-frame-bytes' => 1048576]]);
receive();
$call = receive();
$params = $call['params'];
$header = ['protocol' => 1, 'invocation' => $call['invocation']];

$reply = function (mixed $value) use ($header, $call): void {
    send($header + ['kind' => 'response', 'id' => $call['id'], 'result' => $value]);
};

switch ($call['method']) {
    case 'stashd:plugin/input-plugin.can-resolve':
        $reply(true);
        exit;
    case 'stashd:plugin/input-plugin.resolve':
        $reply(['ok' => ['id' => $params['source']['reference'], 'canonical-reference' => null,
            'estimated-item-count' => null, 'size-bytes' => null, 'size-estimated' => false, 'metadata' => []]]);
        exit;
    case 'stashd:plugin/input-plugin.discover':
        break;
    default:
        exit(2);
}

$message = function (string $method, array $params) use ($header): array {
    static $id = 0;
    ++$id;
    send($header + ['kind' => 'request', 'id' => (string) $id, 'method' => 'stashd:plugin/' . $method,
        'params' => $params]);
    $response = receive();
    need($response['invocation'] === $header['invocation'] && $response['id'] === (string) $id);
    return $response;
};
$variant = fn (string $tag, mixed $value) => ['tag' => $tag, 'value' => $value];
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
