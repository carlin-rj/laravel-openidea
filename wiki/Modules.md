# Laravel modules

In a project that uses [`nwidart/laravel-modules`](https://github.com/nwidart/laravel-modules), the plugin reads the code of each enabled module like the app's own: completion, Ctrl+click and the [hub](Hub.md) cover both.

## Which modules are read

The plugin looks for modules when `composer.json` mentions `nwidart/laravel-modules` or the project has a `modules_statuses.json`.

- The modules marked `true` in `modules_statuses.json` are read. A disabled module is left out everywhere.
- Without that file, every folder with a `module.json` is read.
- The folder is `Modules/`, or the one `config/modules.php` sets in `'paths' => ['modules' => base_path('…')]`. The path must be written as a string.

## What is read

Both layouts of the package work, also mixed in one project.

| What | Classic layout | `app/` layout | Name |
| --- | --- | --- | --- |
| Routes | `Routes/` | `routes/` | as written |
| Controllers | `Http/Controllers/` | `app/Http/Controllers/` | |
| Models | `Models/`, `Entities/` | `app/Models/` | |
| Config | `Config/config.php` | `config/config.php` | `billing.…` |
| Other config files | `Config/taxes.php` → `taxes.…` | `config/taxes.php` → `billing.taxes.…` | |
| Views | `Resources/views/` | `resources/views/` | `billing::invoices.show` |
| Translations | `Resources/lang/` | `lang/`, `resources/lang/` | `billing::messages.paid` |
| Migrations | `Database/Migrations/` | `database/migrations/` | |
| Jobs, listeners, mail, notifications, commands, policies, providers | the folder of the same name | the same under `app/` | |
| Tests | `Tests/` | `tests/` | |

`billing` is the module's name in lowercase, or the `$moduleNameLower` / `$nameLower` property from its service provider (falling back to `alias` in `module.json`). An explicit `mergeConfigFrom(...)` call in the module's service provider overrides the default config name for that file, including concatenation or double-quoted interpolation with `$this->nameLower` / `$this->moduleNameLower`. Ctrl+click on a key inside a module config file jumps back to its usages, and Find Usages matches the same keys.

## Routes and controllers

String actions such as `'InvoiceController@show'` are resolved in the module's `$moduleNamespace`, read from its `RouteServiceProvider`, or in `Modules\<Module>\Http\Controllers`. Ctrl+click goes from the route to the controller and from the controller's method back to its routes. See [Route names](Route-Names.md).

Classes are located through the project's `composer.json` and the `composer.json` of each module.

## Limits

- Blade components and Livewire components inside modules are not completed.
- A view name that a service provider registers under something other than the module's lowercase name, or a `mergeConfigFrom` key built from dynamic expressions other than `$this->nameLower` / `$this->moduleNameLower`, is not followed.

---
[← Wiki home](Home.md)
