<?php

declare(strict_types=1);

namespace Acme\StaticText;

final class Blend
{
    public static function twice(int $n): int
    {
        return $n * 2;
    }

    public function label(): string
    {
        return 'blend';
    }
}
