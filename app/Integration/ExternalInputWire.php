<?php

declare(strict_types=1);

namespace App\Integration;

use RuntimeException;
use stdClass;

/**
 * Decode exact RPC v1 values before passing discovery records to Integration.
 */
final class ExternalInputWire
{
    /**
     * Require every field and reject unknown fields, including resource markers.
     *
     * @param list<string> $fields
     */
    public static function record(mixed $value, array $fields): stdClass
    {
        if (! $value instanceof stdClass || count(get_object_vars($value)) !== count($fields) || array_diff($fields, array_keys(get_object_vars($value))) !== []) {
            throw new RuntimeException('Invalid RPC record.');
        }

        return $value;
    }

    /**
     * Require a WIT string without coercion or normalization.
     */
    public static function text(mixed $value): string
    {
        return is_string($value) ? $value : throw new RuntimeException('Invalid RPC string.');
    }

    /**
     * Preserve metadata strings after checking the shared object and schema rules.
     *
     * @return list<array{schema: string, json: string}>
     */
    public static function metadata(mixed $value): array
    {
        return self::list($value, static function (mixed $facet): array {
            $facet = self::record($facet, ['schema', 'json']);
            $schema = self::text($facet->schema);
            $json = self::text($facet->json);
            if ($schema === '') {
                throw new RuntimeException('Empty RPC metadata schema.');
            }

            PluginJson::validateObject($json);

            return ['schema' => $schema, 'json' => $json];
        });
    }

    /**
     * Check a wire u64 without ever rounding it through a float.
     */
    public static function unsigned(string $value): bool
    {
        return preg_match('/\A(?:0|[1-9][0-9]{0,19})\z/', $value) === 1 && (strlen($value) < 20 || strcmp($value, '18446744073709551615') <= 0);
    }

    /**
     * Check the count before decoding records or allocating domain objects.
     */
    public static function batchCount(mixed $value): int
    {
        $batch = self::record($value, ['items', 'progress']);
        if (! is_array($batch->items)) {
            throw new RuntimeException('Invalid RPC discovery Item list.');
        }

        return count($batch->items);
    }

    /**
     * Translate a complete WIT discovery batch to the shared discovery adapter format.
     *
     * @return array{items: list<array>, progress: array{more?: string, finished?: array}}
     */
    public static function batch(mixed $value): array
    {
        $batch = self::record($value, ['items', 'progress']);
        $progress = self::record($batch->progress, ['tag', 'value']);

        return [
            'items' => self::list($batch->items, self::item(...)),
            'progress' => match ($progress->tag) {
                'more' => ['more' => self::text(self::record($progress->value, ['value'])->value)],
                'finished' => ['finished' => self::finish($progress->value)],
                default => throw new RuntimeException('Invalid RPC discovery progress.'),
            },
        ];
    }

    /**
     * Check a whole observation, including its optional downstream source.
     */
    private static function item(mixed $value): array
    {
        $item = self::record($value, ['id', 'reference', 'source', 'size-bytes', 'size-estimated', 'metadata']);
        $size = $item->{'size-bytes'};
        $estimated = $item->{'size-estimated'};
        if ($size !== null && (! is_string($size) || ! self::unsigned($size)) || ! is_bool($estimated) || $size === null && $estimated) {
            throw new RuntimeException('Invalid RPC discovery size.');
        }

        return [
            'id' => self::text($item->id),
            'reference' => self::text($item->reference),
            'source' => $item->source === null ? null : self::source($item->source),
            'size_bytes' => $size !== null && (string) (int) $size === $size ? (int) $size : $size,
            'size_estimated' => $estimated,
            'metadata' => self::metadata($item->metadata),
        ];
    }

    /**
     * Retain the opaque canonical source, checking each option's actual WIT variant.
     */
    private static function source(mixed $value): array
    {
        $source = self::record($value, ['reference', 'values']);

        return [
            'reference' => $source->reference === null ? null : self::text($source->reference),
            'values' => self::list($source->values, static function (mixed $entry): array {
                $entry = self::record($entry, ['key', 'value']);
                $option = self::record($entry->value, ['tag', 'value']);
                $valid = match ($option->tag) {
                    'boolean' => is_bool($option->value),
                    'text' => is_string($option->value),
                    'number' => is_string($option->value) && (string) (int) $option->value === $option->value,
                    default => false,
                };
                if (! $valid) {
                    throw new RuntimeException('Invalid RPC source option.');
                }

                return ['key' => self::text($entry->key), 'value' => ['tag' => $option->tag, 'value' => $option->value]];
            }),
        ];
    }

    /**
     * Keep exhaustive, partial and indeterminate coverage distinct.
     */
    private static function finish(mixed $value): array
    {
        $finish = self::record($value, ['tag', 'value']);

        return match ($finish->tag) {
            'exhaustive' => [
                'kind' => 'exhaustive',
                'refresh_state' => $finish->value === null ? null : self::text(self::record($finish->value, ['value'])->value),
            ],
            'partial' => ['kind' => 'partial', 'deficiencies' => self::list($finish->value, static function (mixed $entry): array {
                $entry = self::record($entry, ['disposition', 'diagnostic']);
                if (! in_array($entry->disposition, ['retryable', 'terminal', 'unknown'], true)) {
                    throw new RuntimeException('Invalid RPC deficiency disposition.');
                }

                return ['disposition' => $entry->disposition, 'diagnostic' => self::diagnostic($entry->diagnostic)];
            }) ?: throw new RuntimeException('Partial RPC coverage requires at least one deficiency.')],
            'indeterminate' => ['kind' => 'indeterminate', 'diagnostic' => self::diagnostic($finish->value)],
            default => throw new RuntimeException('Invalid RPC terminal coverage.'),
        };
    }

    /**
     * Keep the diagnostic and its evidence together for terminal acceptance.
     */
    private static function diagnostic(mixed $value): array
    {
        $diagnostic = self::record($value, ['message', 'evidence']);

        return ['message' => self::text($diagnostic->message), 'evidence' => self::metadata($diagnostic->evidence)];
    }

    /**
     * Decode a JSON array without admitting objects that happen to have numeric keys.
     *
     * @template T
     * @param callable(mixed): T $decode
     * @return list<T>
     */
    private static function list(mixed $value, callable $decode): array
    {
        if (! is_array($value) || ! array_is_list($value)) {
            throw new RuntimeException('Invalid RPC list.');
        }

        return array_map($decode, $value);
    }
}
