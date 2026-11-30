<?php

declare(strict_types=1);

namespace App\Integration;

use RuntimeException;
use stdClass;

/**
 * Read package and RPC JSON without silently accepting duplicate member names.
 */
final class PluginJson
{
    /**
     * Decode one bounded JSON object, checking names at every nesting level.
     */
    public static function object(string $bytes): stdClass
    {
        self::validateObject($bytes);
        $object = json_decode($bytes, flags: JSON_THROW_ON_ERROR);
        if (! $object instanceof stdClass) {
            throw new RuntimeException('Plugin JSON must be an object.');
        }

        return $object;
    }

    /**
     * Check opaque metadata without mapping its names or values to PHP objects.
     */
    public static function validateObject(string $bytes): void
    {
        if (! str_starts_with(ltrim($bytes, " \t\n\r"), '{') || ! json_validate($bytes, strlen($bytes) + 1)) {
            throw new RuntimeException('Plugin JSON must be a valid UTF-8 object.');
        }

        // The syntax check has run; only string tokens and container boundaries matter here.
        /** @var list<array<array-key, true>> $members */
        $members = [];
        $offset = 0;
        $tokens = '~"(?:[^"\x5c]++|\x5c.)*+"\s*(:)?|[{}\[\]]~s';
        $match = [];
        while (preg_match($tokens, $bytes, $match, PREG_OFFSET_CAPTURE, $offset) === 1) {
            /** @var array{0: array{string, int}, 1?: array{string, int}} $match */
            [$token, $start] = $match[0];
            $offset = $start + strlen($token);
            switch ($token) {
                case '{':
                case '[':
                    $members[] = [];
                    break;
                case '}':
                case ']':
                    array_pop($members);
                    break;
                default:
                    if (isset($match[1])) {
                        $name = (string) json_decode(rtrim(substr($token, 0, -1)), flags: JSON_THROW_ON_ERROR);
                        $depth = count($members) - 1;
                        if (isset($members[$depth][$name])) {
                            throw new RuntimeException('Plugin JSON contains a duplicate member.');
                        }

                        $members[$depth][$name] = true;
                    }
            }
        }

        if (preg_last_error() !== PREG_NO_ERROR) {
            throw new RuntimeException('Could not check plugin JSON member names.');
        }
    }
}
