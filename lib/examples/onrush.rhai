// Energize.rhai — Onrush with the Dockerfile from rush new.
// Commit Cargo.lock and replace the service, domain, image and SSH host.
// Set REGISTRY_USER and an immutable DEPLOY_TAG, then run nrg exec --dry-run.
// Supply REGISTRY_PASSWORD and a stable SECRET_KEY_BASE through nrg secrets.
// Generate the signing key once with rush gen secret.

import "std/recipe" as recipe;

let SERVICE = "myapp";
let DOMAIN = "myapp.example.com";
let APP_PORT = 4321;

// SQLite lives on one host. Keep this volume across container replacements.
// For PostgreSQL, remove the volume, build with PostgreSQL support and
// replace the SQLite URL below with secret("DATABASE_URL").
let volumes = #{};
volumes[SERVICE + "-data"] = "/data";

recipe::standard_deploy(#{
    service:           SERVICE,
    image_repo:        "ghcr.io/myorg/myapp",
    registry:          "ghcr.io",
    registry_user:     env_or("REGISTRY_USER", "deploy"),
    registry_password: secret("REGISTRY_PASSWORD"),
    web_hosts:         ["deploy@web1.example.com"],
    domain:            DOMAIN,
    port:              APP_PORT,
    health_path:       "/health",
    volumes:           volumes,
    envs: #{
        "RUSH_ENV":        "production",
        "RUSH_HOST":       "https://" + DOMAIN,
        "BIND_IP":         "0.0.0.0",
        "PORT":            APP_PORT.to_string(),
        "DATABASE_URL":    "sqlite:/data/" + SERVICE + ".db",
        "SECRET_KEY_BASE": secret("SECRET_KEY_BASE"),
    },
});
