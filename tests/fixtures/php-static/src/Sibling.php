<?php

declare(strict_types=1);

namespace Acme\StaticText;

final class StaticHelper
{
    public static function one(): int
    {
        return 1;
    }
}

final class InstanceHelper
{
    public function two(): int
    {
        return 2;
    }
}
