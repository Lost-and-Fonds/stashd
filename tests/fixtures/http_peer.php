#!/usr/bin/env php
<?php

declare(strict_types=1);

ini_set('display_errors', 'stderr');

function receive(): array
{
    $size = unpack('Nlength', stream_get_contents(STDIN, 4))['length'];
    return json_decode(stream_get_contents(STDIN, $size), true, flags: JSON_THROW_ON_ERROR);
}

function send(array $frame): void
{
    $bytes = json_encode($frame, JSON_THROW_ON_ERROR);
    fwrite(STDOUT, pack('N', strlen($bytes)) . $bytes);
    fflush(STDOUT);
}

function need(bool $condition): void
{
    if (!$condition) {
        exit(2);
    }
}

send(['protocol' => 1, 'kind' => 'request', 'id' => 'hello', 'method' => 'hello',
    'params' => ['min' => 1, 'max' => 1, 'max-frame-bytes' => 4096]]);
receive();
$call = receive();
$params = $call['params'];
$envelope = ['protocol' => 1, 'invocation' => $call['invocation']];
$reply = fn (mixed $result) => send($envelope + ['kind' => 'response', 'id' => $call['id'], 'result' => $result]);
$rpc = function (string $method, array $params = []) use ($envelope): mixed {
    static $sequence = 0;
    $id = 'peer-' . ++$sequence;
    send($envelope + ['kind' => 'request', 'id' => $id, 'method' => 'stashd:plugin/' . $method,
        'params' => (object) $params]);
    $response = receive();
    need($response['invocation'] === $envelope['invocation'] && $response['id'] === $id);
    return $response['result'];
};
$open = fn () => $rpc('http-host.open-http-client');
$drop = fn (array $resource) => $rpc('rpc.resource-drop', compact('resource'));
$read = fn (array $stream) => $rpc('io-host.byte-stream.read', ['self' => $stream]);
$collect = function (array $body) use ($read, $drop): array {
    $bytes = [];
    while (($part = $read($body)['ok']) !== null) {
        need($part !== []);
        array_push($bytes, ...$part);
    }
    need($read($body) === ['ok' => null] && $drop($body) === null);
    return $bytes;
};

$lifecycle = substr($call['method'], strrpos($call['method'], '.') + 1);
$source = $params['source']['reference'] ?? $params['request']['input-id'] ?? $params['item']['id'];
[$mode, $origin] = explode('|', $source, 2);
if ($lifecycle === 'can-resolve') {
    need(!isset($params['credentials']));
    if ($mode === 'probe-http') {
        $open();
        exit(3);
    }
    $reply(true);
    exit;
}

$credentials = $params['credentials'] ?? $params['options']['credentials'];
$credential = $credentials[0]['reference'] ?? null;
$client = $open();
$request = fn (string $path, ?array $reference = null, string $method = 'GET', array $headers = [], ?array $body = null) =>
    $rpc('http-host.http-client.request', ['self' => $client,
        'request' => ['url' => $origin . $path, 'method' => $method, 'credential' => $reference,
            'headers' => $headers, 'body' => $body]]);
$expectPayload = function (array $result) use ($collect): array {
    $response = $result['ok'];
    need($response['status'] === 206);
    need(array_values(array_column(array_filter($response['headers'], fn (array $value) =>
        $value['name'] === 'x-witness'), 'value')) === ['one', 'two']);
    $bytes = $collect($response['body']);
    need($bytes === array_merge([0, 255, 128, 65], array_fill(0, 5000, 255)));
    return $bytes;
};
$header = fn (string $name, string $value) => compact('name', 'value');

if ($mode === 'invalid-method') {
    $request('/forbidden', $credential, 'GET PUT');
    exit(3);
} elseif ($mode === 'denied') {
    need($credentials === [] && $request('/forbidden') === ['error' => 'denied']);
} elseif ($mode === 'untrusted') {
    need($request('/forbidden', $credential)['error']['tag'] === 'unavailable');
} elseif ($mode === 'revocation') {
    need($credentials === [['name' => 'session', 'reference' => ['id' => 'fixture-reference']]]);
    need($rpc('input-host.open-credential', ['reference' => $credential]) === ['error' => 'denied']);
    need($request('/forbidden', ['id' => 'invented']) === ['error' => 'denied']);
    need($request('/forbidden', $credential, 'GET', [$header('Host', 'other.invalid')]) === ['error' => 'denied']);
    $redirect = $request('/redirect', $credential)['ok'];
    need($redirect['status'] === 307 && $collect($redirect['body']) === []);
    $location = array_values(array_column(array_filter($redirect['headers'], fn (array $entry) =>
        $entry['name'] === 'location'), 'value'))[0];
    need($rpc('http-host.http-client.request', ['self' => $client, 'request' =>
        ['url' => $location, 'method' => 'GET', 'credential' => $credential, 'headers' => [], 'body' => null]]) === ['error' => 'denied']);
    need($request('/auth-failed', $credential) === ['error' => 'authentication-rejected']);
    need($request('/rate', $credential) === ['error' => 'rate-limited']);
    foreach (['/rotate', '/remove'] as $path) {
        $response = $request($path, $credential)['ok'];
        need($response['status'] === 200 && $collect($response['body']) === []);
    }
    need($request('/forbidden', $credential) === ['error' => 'credential-unavailable']);
    $response = $request('/revoke')['ok'];
    need($response['status'] === 200 && $collect($response['body']) === []);
    need($request('/forbidden') === ['error' => 'denied']);
} elseif ($mode === 'body-fault') {
    foreach (['/oversize', '/truncated'] as $path) {
        need($request($path, $credential)['error']['tag'] === 'body-failed');
    }
} elseif ($lifecycle === 'discover') {
    need($credentials[0]['name'] === 'session');
    $expectPayload($request('/data', $credential, 'PROPFIND',
        [$header('Range', 'bytes=0-5003'), $header('If-Match', '"fixture"'),
            $header('X-Repeat', 'one'), $header('X-Repeat', 'two')]));
    $item = ['id' => $source, 'reference' => '/data', 'size-bytes' => '5004',
        'size-estimated' => false, 'metadata' => [], 'source' => null];
    need($rpc('input-host.commit-discovery-batch', ['batch' => ['items' => [$item],
        'progress' => ['tag' => 'finished', 'value' => ['tag' => 'exhaustive', 'value' => null]]]]) === ['ok' => null]);
} elseif ($lifecycle === 'acquire') {
    need($credentials[0]['name'] === 'session');
    $io = fn (string $method, array $args = []) => $rpc("io-host.$method", $args);
    $download = $request('/data', $credential);
    if ($download === ['error' => 'rate-limited']) {
        $reply(['error' => ['tag' => 'rate-limited', 'value' => ['message' => 'Provider cooling down', 'retryable' => true]]]);
        exit;
    }
    $binary = $expectPayload($download);
    $area = $io('open-staging-area');
    $writer = $io('staging-area.create', ['self' => $area, 'media-type' => 'application/octet-stream',
        'metadata' => []])['ok'];
    need($io('staged-writer.write', ['self' => $writer, 'bytes' => $binary]) === ['ok' => null]);
    $artifact = $io('staged-writer.finish', ['self' => $writer])['ok'];
    $open = fn () => $io('open-staged-artifact', ['artifact' => $artifact, 'offset' => '1', 'length' => '2'])['ok'];
    $body = $open();
    $answer = $request('/upload', $credential, 'POST', [], $body)['ok'];
    need($answer['status'] === 200 && $collect($answer['body']) === [255, 128]);
    $body = $open();
    need($request('/forbidden', ['id' => 'invented'], 'POST', [], $body) === ['error' => 'denied']);
    if ($mode === 'consumed') {
        $read($body);
        exit(3);
    }
    $drop($client);
    $reply(['ok' => ['artifacts' => [$artifact], 'outcome' => 'complete']]);
    exit;
} else {
    need($credentials[0]['name'] === 'session');
    $expectPayload($request('/data', $credential));
}

need($drop($client) === null);
$reply(match ($lifecycle) {
    'resolve' => ['ok' => ['id' => $source, 'canonical-reference' => null, 'estimated-item-count' => null,
        'size-bytes' => null, 'size-estimated' => false, 'metadata' => []]],
    'discover' => ['ok' => null],
});
