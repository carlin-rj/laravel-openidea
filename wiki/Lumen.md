# Lumen

A project whose `composer.json` requires `laravel/lumen-framework` is read like a Laravel project. The status bar shows *Lumen* and the installed version.

## Routes

Lumen has no `artisan route:list`, so the plugin reads the routes from the code.

1. `bootstrap/app.php` is read for the route files it loads: `require __DIR__.'/../routes/web.php'` or `require base_path('routes/web.php')`, in any folder.
2. Each file gets the `namespace`, `prefix` and `as` of the `$app->router->group([...])` calls around its `require`.
3. Every other file in `routes/` is read too, with `App\Http\Controllers` as its namespace.

```php
$router->get('/users/{id}', ['as' => 'users.show', 'uses' => 'UserController@show']);

$router->group(['prefix' => 'admin', 'namespace' => 'Admin', 'as' => 'admin'], function () use ($router) {
    $router->get('stats', ['as' => 'stats', 'uses' => 'StatsController@index']);
});
```

The second route is `GET /admin/stats`, named `admin.stats`: Lumen joins the names of groups with a dot.

- `route('…')` completes the names, and Ctrl+click opens the route.
- Ctrl+click on `'StatsController@index'` opens the controller or its method, and on the controller's method lists its routes.
- Methods the controller doesn't have are [reported](Inspection-Missing-Controller-Methods.md).
- [Hub › Routes](Hub-Routes.md) lists every route.

## Limits

- Route files loaded in a loop or through a variable are read only when they are in `routes/`.
- Validation rules, directives and middleware come from the plugin's built-in lists, because Lumen doesn't install `laravel/framework`.
- Features that run `artisan route:list`, such as **Check routes** in [Hub › Security](Hub-Security.md), don't work in Lumen.

---
[← Wiki home](Home.md)
