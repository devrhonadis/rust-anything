<?php

declare(strict_types=1);

namespace Acme\StaticText;

final class Consts
{
    public const LIMIT = 10;

    public static function cap(int $n): int
    {
        return min($n, self::LIMIT);
    }
}
