<?php

use App\Integration\PluginConfig;

use function Tempest\env;

return new PluginConfig(root: env('STASHD_PLUGIN_ROOT', default: ''));
