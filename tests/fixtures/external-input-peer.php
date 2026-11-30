#!/usr/bin/env php
<?php

declare(strict_types=1);

/**
 * Send a synthetic RPC message independently of Core's decoder.
 *
 * @param array<string, mixed> $message
 */
function send_input_frame(array $message): void
{
    $json = json_encode($message, JSON_THROW_ON_ERROR);
    fwrite(STDOUT, pack('N', strlen($json)) . $json);
}

/**
 * Read the host reply or request after the fixture sends a frame.
 */
function receive_input_frame(): stdClass
{
    $header = stream_get_contents(STDIN, 4);
    $length = unpack('N', $header)[1];

    return json_decode(stream_get_contents(STDIN, $length), flags: JSON_THROW_ON_ERROR);
}

$mode = trim(file_get_contents('mode'));
if ($mode === 'malformed') {
    $json = '{"note":"\\"}","\\u0069d":"a","id":"b"}';
    fwrite(STDOUT, pack('N', strlen($json)) . $json);
    exit();
}

send_input_frame([
    'protocol' => 1,
    'kind' => 'request',
    'id' => 'hello-fixture',
    'method' => 'hello',
    'params' => ['min' => 1, 'max' => 1, 'max-frame-bytes' => 4096],
]);
receive_input_frame();
$request = receive_input_frame();

switch ($mode) {
    case 'oversized':
        fwrite(STDOUT, pack('N', 1_048_577));
        exit();
    case 'exit':
        exit(17);
    case 'wrong-invocation':
        send_input_frame(['protocol' => 1, 'kind' => 'response', 'id' => $request->id, 'invocation' => 'another-invocation', 'result' => true]);
        exit();
    case 'timeout':
        sleep(30);
        exit();
    case 'log':
        send_input_frame([
            'protocol' => 1,
            'kind' => 'request',
            'id' => 'diagnostic',
            'invocation' => $request->invocation,
            'method' => 'stashd:plugin/logging-host.log',
            'params' => ['message' => 'synthetic diagnostic'],
        ]);
        $reply = receive_input_frame();
        if ($reply->id !== 'diagnostic' || $reply->invocation !== $request->invocation || $reply->result !== null) {
            exit(18);
        }

        send_input_frame([
            'protocol' => 1,
            'kind' => 'response',
            'id' => $request->id,
            'invocation' => $request->invocation,
            'result' => ['error' => ['tag' => 'unsupported', 'value' => ['message' => 'synthetic', 'retryable' => false]]],
        ]);
        exit();
}

fwrite(STDERR, str_repeat('diagnostic', 65_536));
$response = [
    'protocol' => 1,
    'kind' => 'response',
    'id' => $request->id,
    'invocation' => $request->invocation,
    'result' =>
        $mode === 'sandbox'
            && getcwd() === '/plugin'
            && getenv('STASHD_HOST_TEST_SECRET') === false
            && @fopen('php://fd/9', 'r') === false
            && ! is_readable($request->params->source->reference)
            && @file_put_contents('/plugin/write-check', 'no') === false
            && file_put_contents('/tmp/write-check', 'yes') === 3
            && @stream_socket_client('tcp://127.0.0.1:' . trim(file_get_contents('port')), timeout: 0.1) === false,
];
send_input_frame($response);
