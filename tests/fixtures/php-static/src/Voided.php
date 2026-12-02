<?php

declare(strict_types=1);

namespace Acme\StaticText;

final class Voided
{
    public static function size(string $text): int
    {
        return strlen($text);
    }

    public static function reset(): void
    {
    }
}
