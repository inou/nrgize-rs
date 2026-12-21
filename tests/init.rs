//! Integration: `nrg init` scaffolds `Energize.rhai`. Zero test coverage
//! existed for this command — in particular its refuse-to-overwrite branch, which exists
//! specifically to avoid clobbering a project's real orchestration file with the starter
//! template.

use assert_cmd::Command;
use std::fs;

#[test]
fn init_creates_the_default_energize_rhai_file() {
    let dir = tempfile::tempdir().unwrap();

    Command::cargo_bin("nrg")
        .unwrap()
        .current_dir(dir.path())
        .arg("init")
        .assert()
        .success()
        .stdout(predicates::str::contains("Created Energize.rhai"));

    let contents = fs::read_to_string(dir.path().join("Energize.rhai")).unwrap();
    assert!(
        contents.contains("fn deploy()"),
        "template must define a starter deploy() fn:\n{contents}"
    );
    assert!(
        contents.contains("fn uptime()"),
        "template must define a starter uptime() fn:\n{contents}"
    );
}

#[test]
fn init_refuses_to_overwrite_an_existing_energize_rhai() {
    let dir = tempfile::tempdir().unwrap();
    let original = "// a real, hand-written orchestration file\nfn deploy() { print(\"real\"); }\n";
    fs::write(dir.path().join("Energize.rhai"), original).unwrap();

    Command::cargo_bin("nrg")
        .unwrap()
        .current_dir(dir.path())
        .arg("init")
        .assert()
        .failure()
        .stderr(predicates::str::contains("already exists"));

    // The refusal must be real, not just a printed warning — the existing file must survive
    // completely unchanged, not get clobbered by the starter template.
    let contents = fs::read_to_string(dir.path().join("Energize.rhai")).unwrap();
    assert_eq!(
        contents, original,
        "an existing Energize.rhai must not be overwritten by init"
    );
}

#[test]
fn init_template_scaffolds_a_framework_starter_using_the_embedded_stdlib() {
    for (template, needle) in [
        ("rails", "RAILS_ENV"),
        ("django", "DJANGO_SETTINGS_MODULE"),
        ("nextjs", "NODE_ENV"),
        ("phoenix", "PHX_SERVER"),
        ("laravel", "APP_ENV"),
        ("onrush", "RUSH_ENV"),
    ] {
        let dir = tempfile::tempdir().unwrap();

        Command::cargo_bin("nrg")
            .unwrap()
            .current_dir(dir.path())
            .args(["init", "--template", template])
            .assert()
            .success()
            .stdout(predicates::str::contains("Created Energize.rhai"));

        let contents = fs::read_to_string(dir.path().join("Energize.rhai")).unwrap();
        assert!(
            contents.contains(needle),
            "{template} starter missing its own marker:\n{contents}"
        );
        assert!(
            contents.contains("import \"std/recipe\" as recipe;"),
            "{template} starter must import the embedded stdlib:\n{contents}"
        );
    }
}

#[cfg(unix)]
#[test]
fn framework_starters_plan_deployments_with_expected_storage() {
    use std::os::unix::fs::PermissionsExt;
    for (template, migration, binding) in [
        ("rails", "bin/rails db:migrate", "10.0.0.3:5432:5432"),
        (
            "django",
            "python manage.py migrate --noinput",
            "10.0.0.3:5432:5432",
        ),
        (
            "laravel",
            "php artisan migrate --force",
            "10.0.0.3:3306:3306",
        ),
        ("phoenix", "bin/migrate", "10.0.0.3:5432:5432"),
        ("nextjs", "", "10.0.0.3:5432:5432"),
        ("onrush", "", "myapp-data:/data"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let ssh = dir.path().join("ssh");
        fs::write(&ssh, "#!/bin/sh\necho false\n").unwrap();
        fs::set_permissions(&ssh, fs::Permissions::from_mode(0o755)).unwrap();
        Command::cargo_bin("nrg")
            .unwrap()
            .current_dir(dir.path())
            .args(["init", "--template", template])
            .assert()
            .success();

        // The plan deliberately hides the env file. Check its values via the
        // in-memory deployment config without printing them or writing state.
        let env_check = match template {
            "laravel" => {
                r#"cfg.DB_CONNECTION == "mysql" && cfg.DB_URL.secret_ref == "DATABASE_URL""#
            }
            "django" => r#"cfg.ALLOWED_HOSTS == "myapp.example.com,localhost""#,
            "phoenix" => r#"cfg.PHX_HOST == deployed.domain"#,
            "onrush" => {
                r#"deployed.container_port == 4321 && deployed.health_path == "/health" &&
                cfg.PORT == "4321" && cfg.BIND_IP == "0.0.0.0" &&
                cfg.RUSH_ENV == "production" && cfg.RUSH_HOST == "https://" + deployed.domain &&
                cfg.DATABASE_URL == "sqlite:/data/myapp.db" &&
                cfg.SECRET_KEY_BASE.secret_ref == "SECRET_KEY_BASE""#
            }
            _ => r#"cfg.DATABASE_URL != ()"#,
        };
        let file = dir.path().join("Energize.rhai");
        let starter = fs::read_to_string(&file).unwrap();
        fs::write(
            file,
            format!(
                r#"{starter}
let deployed = from_json(state_get("myapp.config"));
let cfg = deployed.envs;
if !({env_check}) {{ throw "incorrect {template} environment"; }}
"#
            ),
        )
        .unwrap();

        let mut cmd = Command::cargo_bin("nrg").unwrap();
        cmd.current_dir(dir.path())
            .env_clear()
            .env("HOME", dir.path().join("home"))
            .env("PATH", dir.path())
            .env("DEPLOY_TAG", "v1.2.3")
            .env("DATABASE_URL", "postgres://u:secretpw@db/x")
            .args(["exec", "--dry-run"]);
        for key in [
            "REGISTRY_PASSWORD",
            "DATABASE_URL",
            "DB_PASSWORD",
            "SECRET_KEY_BASE",
            "DJANGO_SECRET_KEY",
            "APP_KEY",
            "DB_ROOT_PASSWORD",
        ] {
            cmd.env(format!("NRG_SECRET_{key}"), format!("secretpw-{key}"));
        }
        let output = cmd.assert().success().get_output().clone();
        let plan = String::from_utf8_lossy(&output.stdout);
        assert!(plan.contains(binding), "{template}: {plan}");
        if template == "onrush" {
            let mut web = plan
                .lines()
                .filter(|l| l.contains("docker run -d") && l.contains("myapp-web"));
            let start = web.next().expect("expected Onrush web container");
            assert!(start.contains(binding) && start.contains("ghcr.io/myorg/myapp:v1.2.3"));
            assert!(web.next().is_none(), "SQLite must stay on one host");
        }
        assert!(plan.contains("myapp.example.com"), "{template}: {plan}");
        assert!(
            !plan.contains("secretpw")
                && !String::from_utf8_lossy(&output.stderr).contains("secretpw")
                && !plan.contains("probe failed"),
            "{template}: {plan}"
        );
        if !migration.is_empty() {
            assert!(
                plan.lines()
                    .any(|l| l.contains("docker run --rm") && l.contains(migration)),
                "{template}: missing migration in the new image\n{plan}"
            );
        }
    }
}

#[test]
fn init_template_rejects_an_unknown_framework_name() {
    let dir = tempfile::tempdir().unwrap();

    Command::cargo_bin("nrg")
        .unwrap()
        .current_dir(dir.path())
        .args(["init", "--template", "cobol-on-cogs"])
        .assert()
        .failure();

    assert!(
        !dir.path().join("Energize.rhai").exists(),
        "an invalid --template value must not scaffold anything"
    );
}

#[test]
fn init_template_also_refuses_to_overwrite_an_existing_energize_rhai() {
    let dir = tempfile::tempdir().unwrap();
    let original = "// a real, hand-written orchestration file\nfn deploy() { print(\"real\"); }\n";
    fs::write(dir.path().join("Energize.rhai"), original).unwrap();

    Command::cargo_bin("nrg")
        .unwrap()
        .current_dir(dir.path())
        .args(["init", "--template", "rails"])
        .assert()
        .failure()
        .stderr(predicates::str::contains("already exists"));

    let contents = fs::read_to_string(dir.path().join("Energize.rhai")).unwrap();
    assert_eq!(
        contents, original,
        "an existing Energize.rhai must not be overwritten by init --template"
    );
}
