# Roadmap

Laravel OpenIDEA is an independent project. It reuses no code, branding or text from other IDE plugins.

## Done

- Completion and navigation for routes, views, config, env, translations, validation rules, middleware, gates and policies, rate limiters, disks, caches, queues, log channels, connections, mailers, guards, assets, Blade components, Livewire, Inertia, OpenAPI, Sanctum, Spatie Permission, Socialite and broadcast channels.
- Eloquent columns, relations, scopes, casts and model attributes from migrations and models.
- Blade language: highlighting, structure, folding and directive completion.
- Traits, interfaces and base classes completion.
- Inspections and quick fixes, *Generate @property PHPDoc*, related class or view.
- The hub: 40+ sections with filters and sorting, Artisan, Tinker, logs, Live Audit, profiles, debug calls, ecosystem and AI agents.
- MCP server for AI agents and Laravel Boost integration.
- Folio pages as routes, named routes from the route cache, and pivot attributes.
- Hover on Laravel strings, and Find Usages and Rename for route names, config keys and translation keys.
- Inlay hints for route URIs and names, controller routes, config values and translations.
- Lumen projects, `nwidart/laravel-modules`, string route actions and methods called on objects from the container.
- Inspections that create what's missing: views, Livewire components, Inertia pages and controller methods, plus unknown config keys with Laravel's own defaults.

## Next

| Item | Notes |
| --- | --- |
| Create missing Blade components | Quick fix to create a Blade component class and view |
| Route actions from the hub | "Add route" when a name is used but not defined |
| More packages | laravel-data, Filament resources, Nova |

## Needs new OpenIDEA plugin APIs

These need host APIs that OpenIDEA doesn't offer yet. They would be proposed upstream first.

| Item | API |
| --- | --- |
| Typed model members everywhere | access to the IDE's PHP types (`project.symbols` has names only) |
| Rename a view (moving its file) | a rename that can move files from a plugin's index |
| Storage path completion (`Storage::get('…')`) | listing ignored files (`storage/app` is git-ignored) |
