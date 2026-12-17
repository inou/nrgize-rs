// =============================================================================
// Energize.rhai — Laravel Deployment
// =============================================================================
//
// Zero-downtime Docker deployment for Laravel, built on the shared standard_deploy
// recipe (see the `import` line below). Migrations run ONCE on the NEW
// image (pre_deploy), then a rolling deploy with a /up health check.
//
// Required secrets: REGISTRY_PASSWORD, APP_KEY, DATABASE_URL, DB_PASSWORD, DB_ROOT_PASSWORD
// Set DEPLOY_TAG to an immutable tag for rollback (defaults to latest).
// =============================================================================

import "std/recipe" as recipe;

let SERVICE = "myapp";
let DOMAIN = "myapp.example.com";
// Replace the database hostname and private bind address (10.0.0.3) together.
// Only the web hosts should be able to reach the published database/cache ports.
let DB_HOST = "deploy@db.example.com";
let APP_PORT = 8000;   // HTTP port, e.g. Octane. PHP-FPM needs an HTTP frontend.

recipe::standard_deploy(#{
    service:           SERVICE,
    image_repo:        "ghcr.io/myorg/myapp",
    registry:          "ghcr.io",
    registry_user:     env_or("REGISTRY_USER", "deploy"),
    registry_password: secret("REGISTRY_PASSWORD"),
    web_hosts:         ["deploy@web1.example.com", "deploy@web2.example.com"],
    db_host:           DB_HOST,
    domain:            DOMAIN,
    port:              APP_PORT,
    health_path:       "/up",
    envs: #{
        "APP_ENV":          "production",
        "APP_DEBUG":        "false",
        "APP_KEY":          reveal(secret("APP_KEY")),
        "APP_URL":          env_or("APP_URL", "https://" + DOMAIN),
        "LOG_CHANNEL":      "stderr",
        "DB_CONNECTION":    "mysql",
        "DB_URL":           reveal(secret("DATABASE_URL")),
        "REDIS_HOST":       recipe::db_hostname(DB_HOST),
        "REDIS_PORT":       "6379",
        "CACHE_STORE":      "redis",
        "SESSION_DRIVER":   "redis",
        "QUEUE_CONNECTION": "redis",
    },
    // Warm caches at web container startup. This migration container is temporary.
    pre_deploy: "php artisan migrate --force",
    accessories: [
        #{ name: SERVICE + "-mysql", image: "mysql:8",
           ports: #{ "10.0.0.3:3306": "3306" },
           envs: #{ "MYSQL_DATABASE": SERVICE, "MYSQL_USER": SERVICE,
                    "MYSQL_PASSWORD": reveal(secret("DB_PASSWORD")),
                    "MYSQL_ROOT_PASSWORD": reveal(secret("DB_ROOT_PASSWORD")) },
           volumes: #{ "myapp-mysql-data": "/var/lib/mysql" } },
        #{ name: SERVICE + "-redis", image: "redis:7-alpine",
           ports: #{ "10.0.0.3:6379": "6379" }, volumes: #{ "myapp-redis-data": "/data" } },
    ],
});
