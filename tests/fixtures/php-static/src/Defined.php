<?php

declare(strict_types=1);

namespace Acme\StaticText;

define('ACME_STATIC_LIMIT', 10);

final class Defined
{
    public static function bounded(int $n): int
    {
        return min($n, ACME_STATIC_LIMIT);
    }
}
