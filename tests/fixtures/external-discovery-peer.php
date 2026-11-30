#!/usr/bin/env php
<?php

declare(strict_types=1);

/**
 * Write an independent, length-prefixed RPC v1 frame.
 */
function discovery_send(array $frame): void
{
    $json = json_encode($frame, JSON_THROW_ON_ERROR);
    fwrite(STDOUT, pack('N', strlen($json)) . $json);
}

/**
 * Require a complete host frame before advancing the peer.
 */
function discovery_receive(): stdClass
{
    $length = unpack('N', stream_get_contents(STDIN, 4))[1];

    return json_decode(stream_get_contents(STDIN, $length), flags: JSON_THROW_ON_ERROR);
}

/**
 * Send a callback and check its exact correlated reply, when the caller expects one.
 */
function discovery_call(stdClass $request, string $id, string $method, array $params, mixed $expected, bool $read = true): void
{
    discovery_send([
        'protocol' => 1,
        'kind' => 'request',
        'id' => $id,
        'invocation' => $request->invocation,
        'method' => 'stashd:plugin/' . $method,
        'params' => $params,
    ]);
    if ($read) {
        $reply = discovery_receive();
        if ($reply->kind !== 'response' || $reply->invocation !== $request->invocation || $reply->id !== $id || json_encode($reply->result) !== json_encode($expected)) {
            exit(22);
        }
    }
}

/**
 * Supply an observation with optional canonical source, both 64-bit limits and exact JSON.
 */
function discovery_item(string $id): array
{
    return [
        'id' => $id,
        'reference' => "fixture:\0" . $id,
        'source' => [
            'reference' => null,
            'values' => [
                ['key' => 'minimum', 'value' => ['tag' => 'number', 'value' => '-9223372036854775808']],
                ['key' => 'literal', 'value' => ['tag' => 'text', 'value' => "a\0b"]],
                ['key' => 'flag', 'value' => ['tag' => 'boolean', 'value' => false]],
            ],
        ],
        'size-bytes' => '18446744073709551615',
        'size-estimated' => true,
        'metadata' => [['schema' => ' ', 'json' => ' { "z":1,"a": 2 } ']],
    ];
}

[$mode, $revision] = explode(':', trim(file_get_contents('mode')));
discovery_send([
    'protocol' => 1,
    'kind' => 'request',
    'id' => 'hello',
    'method' => 'hello',
    'params' => ['min' => 1, 'max' => 1, 'max-frame-bytes' => 4096],
]);
discovery_receive();
$request = discovery_receive();
$response = ['protocol' => 1, 'kind' => 'response', 'id' => $request->id, 'invocation' => $request->invocation];
if ($request->method === 'stashd:plugin/input-plugin.can-resolve') {
    discovery_send([...$response, 'result' => $request->params->source->reference === 'fixture:' . $mode]);
    exit();
}

if ($request->method === 'stashd:plugin/input-plugin.resolve') {
    discovery_send([
        ...$response,
        'result' => [
            'ok' => [
                'id' => 'input:' . $mode,
                'canonical-reference' => null,
                'estimated-item-count' => null,
                'size-bytes' => null,
                'size-estimated' => false,
                'metadata' => [],
            ],
        ],
    ]);
    exit();
}

$scan = $request->params->request;
if ($request->method !== 'stashd:plugin/input-plugin.discover' || $scan->{'input-id'} !== 'input:' . $mode || $scan->options !== [] || $request->params->credentials !== []) {
    exit(23);
}

$position = $scan->continuation->value ?? null;
$cursor = "after\0" . $revision . " \n";
$baseline = "refresh\0" . $revision;
$commit = static function (string $id, array $items, array $progress, bool $read = true, array $expected = ['ok' => null]) use ($request): void {
    discovery_call($request, $id, 'input-host.commit-discovery-batch', ['batch' => ['items' => $items, 'progress' => $progress]], $expected, $read);
};
$more = ['tag' => 'more', 'value' => ['value' => $cursor]];
$finish = ['tag' => 'exhaustive', 'value' => ['value' => $baseline]];
$diagnostic = ['message' => "coverage\0witness", 'evidence' => [['schema' => 'fixture:coverage:1', 'json' => ' {"detail": true} ']]];

switch ($mode) {
    case 'precommit':
        sleep(55);
        exit();
    case 'oversized':
        fwrite(STDOUT, pack('N', 1_048_577));
        exit();
    case 'too-many':
        $commit('one', array_fill(0, $scan->{'maximum-items-per-batch'} + 1, discovery_item('too-many')), $more, expected: ['error' => 'rejected']);
        exit();
    case 'malformed':
        $bad = discovery_item('bad');
        $bad['source']['values'][0]['value']['value'] = '-9223372036854775809';
        $commit('one', [discovery_item('first-well-formed'), $bad], $more, read: false);
        exit();
    case 'bad-metadata':
        $bad = discovery_item('bad');
        $bad['metadata'][0]['json'] = '{"outer":{"member":1,"member":2}}';
        $commit('one', [$bad], $more, read: false);
        exit();
    case 'bad-coverage':
        $commit('one', [], ['tag' => 'finished', 'value' => ['tag' => 'partial', 'value' => []]], read: false);
        exit();
    case 'bad-progress':
        discovery_call($request, 'gap', 'progress-host.report-progress', ['progress' => ['stage' => 'scan', 'fraction' => 1.01]], null, read: false);
        exit();
    case 'unauthorized':
        discovery_call(
            $request,
            'drop',
            'rpc.resource-drop',
            ['resource' => ['$resource' => ['type' => 'stashd:plugin/input-host.credential-access', 'id' => 'old']]],
            null,
            read: false,
        );
        exit();
    case 'stale-invocation':
        $stale = clone $request;
        $stale->invocation = 'another-invocation';
        discovery_call($stale, 'commit', 'input-host.commit-discovery-batch', ['batch' => ['items' => [discovery_item('old')], 'progress' => $more]], null, read: false);
        exit();
    case 'premature-success':
        discovery_send([...$response, 'result' => ['ok' => null]]);
        exit();
    case 'partial':
    case 'indeterminate':
    case 'clear':
        if ($scan->intent === 'refresh') {
            if ($scan->{'refresh-state'}->value !== $baseline || $position !== null) {
                exit(24);
            }

            $finish = match ($mode) {
                'partial' => ['tag' => 'partial', 'value' => [['disposition' => 'terminal', 'diagnostic' => $diagnostic]]],
                'indeterminate' => ['tag' => 'indeterminate', 'value' => $diagnostic],
                'clear' => ['tag' => 'exhaustive', 'value' => null],
            };
        } elseif ($scan->{'refresh-state'} !== null) {
            exit(25);
        }

        $items = $finish['tag'] === 'partial' ? [discovery_item('despite-gap')] : [];
        $commit('terminal', $items, ['tag' => 'finished', 'value' => $finish]);
        discovery_send([...$response, 'result' => ['ok' => null]]);
        exit();
}

discovery_call($request, 'diagnostic', 'logging-host.log', ['message' => 'begin scan'], null);
discovery_call($request, 'progress', 'progress-host.report-progress', ['progress' => ['stage' => 'scan', 'fraction' => 0.5]], null);
if ($position === null) {
    if ($mode === 'ack-loss' && $revision === 'old') {
        // Leave the reply unread until the driver kills this process after commit.
        $commit('one', [discovery_item('first-' . $revision)], $more, read: false);
        sleep(55);
        exit();
    }

    $commit('one', [discovery_item('first-' . $revision)], $more);
    if ($mode === 'cancel') {
        proc_open(['php', '-r', 'sleep(55);', basename(__FILE__) . '-helper'], [0 => ['file', '/dev/null', 'r']], $unused);
        sleep(55);
        exit();
    }
} elseif ($position !== $cursor) {
    exit(26);
}

$commit('terminal', [discovery_item('last-' . $revision)], ['tag' => 'finished', 'value' => $finish]);
if ($mode === 'after-terminal') {
    $commit('extra', [discovery_item('must-not-be-accepted')], $more, expected: ['error' => 'rejected']);
}

if ($mode === 'terminal-wait') {
    // Keep the lifecycle response outstanding so the driver can interrupt after acceptance.
    sleep(55);
}

discovery_send([...$response, 'result' => ['ok' => null]]);
