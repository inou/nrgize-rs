//! Exercise the real CLI and embedded modules against a local, scripted transport.
use assert_cmd::Command;
use serde_json::{json, Value};
use std::{fs, os::unix::fs::PermissionsExt};

struct Project(tempfile::TempDir);
impl Project {
    fn new(script: &str) -> Self {
        let p = Self(tempfile::tempdir().unwrap());
        p.write("Energize.rhai", script);
        p.write("ssh",r#"#!/bin/sh
host=""
cmd=""
for arg do host=$cmd; cmd=$arg; done
echo "$host $cmd" >> trace
echo "$cmd" >> calls
case "$cmd" in
  *"docker pull 'app:v1'"*) echo "Digest: sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa" ;;
  *"docker images 'app'"*) printf 'v1|2025\nv2|2026\nv0|2024\n' ;;
  *"inspect"*'State.Health'*)
    case "$cmd" in
      *"'podman' inspect"*"'app-web'") echo 'No such object: absent' >&2; exit 1 ;;
      *"'podman' inspect"*"'app-web-v3-13001'") cat orphan || { echo 'No such object: stale' >&2; exit 1; } ;;
      *"'app-web'") cat inspect ;;
      *) echo 'No such object: stale' >&2; exit 1 ;;
    esac ;;
  *"/id/app"*) cat route 2>/dev/null || echo 200 ;;
  *"http_code"*) echo 200 ;;
  *"nc -z"*) exit 1 ;;
  *"mktemp -d"*) echo /tmp/envtest ;;
  *"envtest"*) cat >> payload ;;
  *"caddy.json"*) cat >/dev/null ;;
  "rendezvous")
    touch "ready-$host"
    for i in $(seq 1 50); do
      if test -f ready-web1 && test -f ready-web2; then exit 0; fi
      sleep 0.05
    done
    exit 12 ;;
  "race")
    if test "$host" = web1; then sleep 0.1; exit 11; fi
    sleep 0.3 ;;
  "measure") cat "reading-$host" || exit 1 ;;
  "check-window"|"measure-series")
    n=$(grep -c "^$host $cmd$" trace)
    v=$(sed -n "${n}p" "$cmd-$host")
    case "$v" in
      hang) sleep 20 ;;
      fail) exit 1 ;;
      "") exit 66 ;;
      *) echo "$v" ;;
    esac ;;
  *"canary-fail"*) exit 13 ;;
esac
exit 0
"#);
        fs::set_permissions(p.0.path().join("ssh"), fs::Permissions::from_mode(0o755)).unwrap();
        p
    }
    fn write(&self, file: &str, text: &str) {
        fs::write(self.0.path().join(file), text).unwrap();
    }
    fn read(&self, file: &str) -> String {
        fs::read_to_string(self.0.path().join(file)).unwrap()
    }
    fn cmd(&self, args: &[&str]) -> Command {
        let mut c = Command::cargo_bin("nrg").unwrap();
        c.current_dir(self.0.path()).args(args).env(
            "PATH",
            format!(
                "{}:{}",
                self.0.path().display(),
                std::env::var("PATH").unwrap()
            ),
        );
        c
    }
    fn state(&self) -> Value {
        serde_json::from_str::<Value>(&self.read(".energize/state.json")).unwrap()["data"].clone()
    }
    fn seed(&self, pending: bool) {
        fs::create_dir_all(self.0.path().join(".energize")).unwrap();
        let mut data = json!({"app.version":"v2","app.image":"app:v2","app.prev":"app:v1","app.target.web1":"localhost:13000"});
        if pending {
            data["app.transition.web1"]=json!(json!({"old_target":"localhost:13001","new_name":"app-web-v2-13000","new_port":13000,"image":"app:v2"}).to_string());
        }
        self.write(
            ".energize/state.json",
            &json!({"version":1,"data":data}).to_string(),
        );
        self.write(
            "inspect",
            r#"true|healthy|app:v2|{"3000/tcp":[{"HostIp":"127.0.0.1","HostPort":"13000"}]}"#,
        );
        self.write("route",r#"{"@id":"app","handle":[{"handler":"reverse_proxy","upstreams":[{"dial":"localhost:13000"}]}]}"#);
    }
}

#[test]
fn status_reconcile_and_recheck() {
    let p = Project::new("");
    p.seed(true);
    let status = ["status", "app", "--check", "--json"];
    p.cmd(&status)
        .assert()
        .failure()
        .stdout(predicates::str::contains("\"pending\": true"));
    p.cmd(&["reconcile", "app", "--dry-run"]).assert().success();
    assert!(p.state()["app.transition.web1"].is_string());
    assert!(!p.read("calls").contains("mkdir"));
    p.cmd(&["reconcile", "app", "--apply"]).assert().success();
    assert!(p.state()["app.transition.web1"].is_null());
    p.cmd(&status).assert().success();
    p.write("inspect", &p.read("inspect").replace("app:v2", "app:v1"));
    p.cmd(&status)
        .assert()
        .failure()
        .stdout(predicates::str::contains("\"drifted\": true"));
}

#[test]
fn inconsistent_routing_never_clears_the_journal() {
    let p = Project::new("");
    p.seed(true);
    p.write("route", &p.read("route").replace("13000", "13001"));
    p.cmd(&["reconcile", "app", "--apply"]).assert().failure();
    assert!(p.state()["app.transition.web1"].is_string());
}

#[test]
fn validation_rejects_bad_options_before_commands() {
    for cfg in [
        "health_atempts:3",
        "health_attempts:1,health_consecutive:2",
        "batch_size:0",
        "canary:2",
        "history_limit:1",
    ] {
        let p = Project::new(&format!(
            r#"import "std/deploy" as d; fn ship() {{d::deploy(["web1"],"app:v1","app",#{{{cfg}}});}}"#
        ));
        p.cmd(&["validate", "ship"]).assert().failure();
        assert!(!p.0.path().join("calls").exists());
    }
}

#[test]
fn json_plan_is_redacted_and_does_not_write_state() {
    let p = Project::new(r#"fn ship() {local_exec("echo "+reveal(secret("FOO")));}"#);
    let o = p
        .cmd(&["run", "ship", "--dry-run", "--json"])
        .env("NRG_SECRET_FOO", "hidden-value")
        .output()
        .unwrap();
    let v: Value = serde_json::from_slice(&o.stdout).unwrap();
    assert!(o.status.success());
    assert_eq!(v["execution_verified"], false);
    assert_eq!(v["actions"][0]["detail"], "echo ***");
    assert!(!p.0.path().join(".energize").exists());
    p.cmd(&["run", "ship", "--json"]).assert().failure();
}

#[test]
fn history_replays_named_release_and_rotated_secret() {
    let p = Project::new(
        r#"import "std/deploy" as d;
        fn ship(tag) {d::deploy(["web1"],"app:"+tag,"app",#{skip_build:true,skip_push:true,envs:#{KEY:secret("API")},health_path:"/"+tag});}"#,
    );
    for v in ["v1", "v2", "v3"] {
        p.cmd(&["run", "ship", v])
            .env("NRG_SECRET_API", "original-value")
            .assert()
            .success();
    }
    for file in ["state.json", "state.json.bak", "runs.jsonl", "audit.log"] {
        assert!(!p
            .read(&format!(".energize/{file}"))
            .contains("original-value"));
    }
    assert!(p.state()["app.config"]
        .as_str()
        .unwrap()
        .contains("secret_ref"));
    let o = p.cmd(&["history", "app", "--json"]).output().unwrap();
    let rows: Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(rows[2]["version"], "v1");
    assert!(rows[0].get("config").is_none());
    p.cmd(&["rollback", "app", "--to", "v1"])
        .env("NRG_SECRET_API", "rotated-value")
        .assert()
        .success();
    assert_eq!(p.state()["app.image"], "app:v1");
    assert!(p.state()["app.config"].as_str().unwrap().contains("/v1"));
    assert!(p.read("payload").contains("KEY=rotated-value"));
    p.cmd(&["rollback", "app", "--to", "#2"])
        .env("NRG_SECRET_API", "rotated-value")
        .assert()
        .success();
    assert_eq!(p.state()["app.image"], "app:v2");
    p.cmd(&["rollback", "app", "--to", "absent"])
        .assert()
        .failure();
}

#[test]
fn digest_is_pinned_before_migration_and_carried_into_history() {
    let p = Project::new(
        r#"import "std/deploy" as d;
        d::deploy(["web1"],"app:v1","app",#{skip_build:true,skip_push:true,pin_digest:true,pre_deploy:"migrate"});"#,
    );
    p.cmd(&["exec"]).assert().success();
    let pinned = format!("app@sha256:{}", "a".repeat(64));
    assert_eq!(p.state()["app.image"], pinned);
    assert_eq!(p.state()["app.version"], "v1");
    assert!(p
        .read("calls")
        .contains(&format!("run --rm '{pinned}' migrate")));
}

#[test]
fn failed_canary_gate_unwinds_before_the_next_batch() {
    let p = Project::new(
        r#"import "std/deploy" as d;
        d::deploy(["web1","web2"],"app:v1","app",#{skip_build:true,skip_push:true,canary:1,batch_size:1,batch_check:"canary-fail"});"#,
    );
    p.cmd(&["exec"])
        .assert()
        .failure()
        .stderr(predicates::str::contains("Batch verification failed"));
    assert_eq!(
        p.read("calls")
            .matches("run -d --restart unless-stopped --name 'app-web-")
            .count(),
        1
    );
    assert!(p.read("calls").contains("rm -f 'app-web-v1-"));
    assert!(p.state()["app.history"].is_null());
}

#[test]
fn shared_state_has_one_history_and_private_local_audit() {
    let shared = tempfile::tempdir().unwrap();
    fs::set_permissions(shared.path(), fs::Permissions::from_mode(0o700)).unwrap();
    let p = Project::new(r#"state_set("app.image","app:v1"); state_set("app.version","v1");"#);
    let q = Project::new("");
    p.cmd(&["exec"])
        .env("NRG_STATE_DIR", shared.path())
        .assert()
        .success();
    q.cmd(&["history", "app"])
        .env("NRG_STATE_DIR", shared.path())
        .assert()
        .success()
        .stdout(predicates::str::contains("app:v1"));
    assert!(shared.path().join("state.lock").exists());
    assert!(shared.path().join("state.write.lock").exists());
    assert!(!p.0.path().join(".energize/state.json").exists());
    assert!(p.0.path().join(".energize/audit.log").exists());
    q.cmd(&["history", "app"])
        .env("NRG_STATE_DIR", "relative")
        .assert()
        .failure();
}

#[test]
fn encrypted_state_persists_across_invocations_and_migrates_backup() {
    if std::process::Command::new("age-keygen")
        .arg("--version")
        .output()
        .is_err()
    {
        return;
    }
    let p = Project::new(r#"state_set("app.image","sensitive-image");"#);
    p.cmd(&["secrets", "init"]).assert().success();
    p.cmd(&["exec"]).assert().success();
    p.cmd(&["exec"])
        .env("NRG_STATE_ENCRYPT", "1")
        .assert()
        .success();
    p.cmd(&["exec"]).assert().success();
    for file in ["state.json", "state.json.bak"] {
        let content = p.read(&format!(".energize/{file}"));
        assert!(content.starts_with("ENC[") && !content.contains("sensitive-image"));
    }
    p.cmd(&["history", "app"])
        .assert()
        .success()
        .stdout(predicates::str::contains("sensitive-image"));
}

#[test]
fn pruning_keeps_pinned_rollback_tag() {
    let p = Project::new(
        r#"import "std/deploy" as d;
        d::deploy(["web1"],"app:v1","app",#{skip_build:true,skip_push:true,pin_digest:true});
        d::deploy(["web1"],"app:v2","app",#{skip_build:true,skip_push:true,keep_images:0});"#,
    );
    p.cmd(&["exec"]).assert().success();
    let calls = p.read("calls");
    assert!(calls.contains("rmi 'app:v0'"));
    assert!(!calls.contains("rmi 'app:v1'"));
}

#[test]
fn new_host_has_no_implicit_rollback_and_old_host_survives_retention() {
    let p = Project::new(
        r#"import "std/deploy" as d;
        fn ship(host,tag) { d::deploy([host],"app:"+tag,"app",#{skip_build:true,skip_push:true,history_limit:2}); }"#,
    );
    for (host, tag) in [("web1", "v1"), ("web1", "v2"), ("web2", "v3")] {
        p.cmd(&["run", "ship", host, tag]).assert().success();
    }
    let before = p.read("calls");
    p.cmd(&["rollback", "app", "--host", "web2"])
        .assert()
        .failure();
    assert_eq!(p.read("calls"), before);
    for tag in ["v4", "v5", "v6"] {
        p.cmd(&["run", "ship", "web2", tag]).assert().success();
    }
    let o = p
        .cmd(&["status", "app", "--offline", "--json"])
        .output()
        .unwrap();
    let report: Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(report[0]["mixed"], true);
    let book: Value = serde_json::from_str(p.state()["app.history"].as_str().unwrap()).unwrap();
    assert_eq!(book["entries"].as_array().unwrap().len(), 4);
    p.cmd(&["rollback", "app", "--host", "web1"])
        .assert()
        .success();
    assert_eq!(p.state()["app.image"], "app:v1");
}

#[test]
fn pin_failure_precedes_migration() {
    let p = Project::new(
        r#"import "std/deploy" as d;
        d::deploy(["web1"],"app:v2","app",#{skip_build:true,skip_push:true,pin_digest:true,pre_deploy:"migrate"});"#,
    );
    p.cmd(&["exec"])
        .assert()
        .failure()
        .stderr(predicates::str::contains("Cannot pin"));
    assert!(!p.read("calls").contains("migrate"));
}

#[test]
fn purge_preserves_unselected_journals_and_sanitizes_the_final_backup() {
    let p = Project::new(
        r#"import "std/deploy" as d;
        d::deploy(["web1","web2"],"app:v1","app",#{skip_build:true,skip_push:true});
        state_set("app.transition.web3","pending");"#,
    );
    p.cmd(&["exec"]).assert().success();
    for host in ["web1", "web2"] {
        p.cmd(&["remove", "app", "--host", host, "--yes", "--purge-state"])
            .assert()
            .success();
        let data = p.state();
        assert_eq!(data["app.transition.web3"], "pending");
        let book: Value = serde_json::from_str(data["app.history"].as_str().unwrap()).unwrap();
        assert!(book["hosts"].get(host).is_none());
    }
    p.cmd(&["remove", "app", "--host", "web3", "--yes", "--purge-state"])
        .assert()
        .success();
    for file in ["state.json", "state.json.bak"] {
        assert!(!p.read(&format!(".energize/{file}")).contains("app."));
    }
}

#[test]
fn app_audit_records_target_without_command_payload() {
    let p = Project::new("");
    p.seed(false);
    p.cmd(&[
        "app",
        "exec",
        "app",
        "--host",
        "web1",
        "--",
        "echo",
        "private-payload",
    ])
    .assert()
    .success();
    let audit = p.read(".energize/audit.log");
    assert!(!audit.contains("private-payload"));
    for line in audit.lines() {
        let entry: Value = serde_json::from_str(line).unwrap();
        assert_eq!(entry["target"], "app");
        assert_eq!(entry["args"], json!(["exec", "--host=web1"]));
    }
    assert_eq!(audit.lines().count(), 2);
}

#[test]
fn invalid_recipe_never_starts_an_accessory() {
    let p = Project::new(
        r#"import "std/recipe" as r;
        r::standard_deploy(#{service:"app",image_repo:"app",web_hosts:["web1"],
          db_host:"db",accessories:[#{name:"cache",image:"redis"}],pre_deploy_undo:"undo"});"#,
    );
    p.cmd(&["exec"])
        .assert()
        .failure()
        .stderr(predicates::str::contains("cfg.pre_deploy_undo"));
    assert!(!p.0.path().join("calls").exists());
}

const PARALLEL: &str = r#"import "std/deploy" as d;
    fn ship(tag) {
        d::deploy(["web1","web2","web3"],"app:"+tag,"app",#{
            runtimes:#{web2:"podman"},skip_build:true,skip_push:true,parallelism:2,batch_size:2,
            metric:#{command:"measure",min:0,max:0.1,samples:2},pre_deploy_cmd:"rendezvous"
        });
    }"#;

#[test]
fn parallel_metric_failure_unwinds_all_started_hosts_and_stops_next_batch() {
    let p = Project::new(PARALLEL);
    p.write("reading-web1", "0.05");
    p.write("reading-web2", "0.5");
    p.cmd(&["run", "ship", "bad"])
        .assert()
        .failure()
        .stderr(predicates::str::contains(
            "Metric outside allowed range on web2",
        ));
    let trace = p.read("trace");
    assert!(trace.contains("web1 docker rm -f 'app-web-bad-"));
    assert!(trace.contains("web2 podman rm -f 'app-web-bad-"));
    assert!(!trace.contains("web3 rendezvous"));
    assert!(p.state()["app.history"].is_null());
    for h in ["web1", "web2"] {
        assert!(p.state()[format!("app.transition.{h}")].is_null());
    }
}

#[test]
fn mixed_runtimes_survive_commit_and_rollback() {
    let p = Project::new(PARALLEL);
    for h in ["web1", "web2", "web3"] {
        p.write(&format!("reading-{h}"), "0.05");
    }
    for v in ["v1", "v2"] {
        p.cmd(&["run", "ship", v]).assert().success();
    }
    p.write("trace", "");
    p.cmd(&["rollback", "app"]).assert().success();
    p.cmd(&["logs", "app"]).assert().success();
    p.cmd(&["app", "exec", "app", "--host", "web2", "--", "ls"])
        .assert()
        .success();
    p.cmd(&["status", "app"]).assert().success();
    p.cmd(&["remove", "app", "--yes"]).assert().success();
    let trace = p.read("trace");
    for action in ["pull 'app:v1'", "run -d", "logs", "rm -f 'app-web'"] {
        assert!(trace.contains(&format!("web2 podman {action}")), "{trace}");
        assert!(trace.contains(&format!("web1 docker {action}")), "{trace}");
    }
    assert!(trace.contains("web2 podman exec"));
    assert!(trace.contains("web2 'podman' inspect"));
    let o = p.cmd(&["history", "app", "--json"]).output().unwrap();
    let rows: Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(rows[0]["operation"], "rollback");
    assert_eq!(rows[1]["metrics"]["web2"], json!([0.05, 0.05]));
    assert_eq!(rows[0]["runtimes"]["web2"], "podman");
    assert_eq!(rows[0]["targets"]["web2"], "localhost:13000");
}

#[test]
fn verify_and_restore_corrupt_primary_without_rotating_the_backup() {
    let p = Project::new("");
    p.seed(false);
    let legacy = p.read(".energize/state.json");
    p.write(".energize/state.json.bak", &legacy);
    p.write(".energize/state.json", "torn");
    p.cmd(&["restore"]).assert().success();
    p.cmd(&["restore", "--apply", "--dest", "stage"])
        .assert()
        .failure();
    assert_eq!(p.read(".energize/state.json"), "torn");
    p.cmd(&["restore", "--apply"]).assert().success();
    assert_eq!(p.read(".energize/state.json.bak"), legacy);
    assert_eq!(p.state()["app.image"], "app:v2");
    let recovered = fs::read_dir(p.0.path().join(".energize"))
        .unwrap()
        .flatten()
        .find(|f| {
            f.file_name()
                .to_string_lossy()
                .starts_with("state.json.pre-restore-")
        })
        .unwrap();
    assert_eq!(fs::read_to_string(recovered.path()).unwrap(), "torn");
    assert_eq!(
        recovered.metadata().unwrap().permissions().mode() & 0o777,
        0o600
    );
    p.cmd(&["rollback", "app"]).assert().success();
    assert_eq!(p.state()["app.image"], "app:v1");
    assert!(p.state()["app.history"].is_string());
    let saved = p.read(".energize/state.json");
    for invalid in [
        "broken",
        r#"{"version":999,"data":{}}"#,
        r#"{"version":1,"data":{"app.version":"v1","app.history":"{"}}"#,
    ] {
        p.write(".energize/state.json.bak", invalid);
        p.cmd(&["restore", "--apply"]).assert().failure();
        assert_eq!(p.read(".energize/state.json"), saved);
    }
}

#[test]
fn encrypted_shared_backup_restores_every_destination() {
    if std::process::Command::new("age-keygen")
        .arg("--version")
        .output()
        .is_err()
    {
        return;
    }
    let p = Project::new(
        r#"state_set("app.version","hidden-version");state_set("app.image","hidden-image");"#,
    );
    let dir = tempfile::tempdir().unwrap();
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
    p.cmd(&["secrets", "init"]).assert().success();
    for dest in ["default", "stage", "stage"] {
        p.cmd(&["exec", "--dest", dest])
            .env("NRG_STATE_DIR", dir.path())
            .env("NRG_STATE_ENCRYPT", "1")
            .assert()
            .success();
    }
    fs::write(dir.path().join("state.json"), "ENC[damaged]").unwrap();
    p.cmd(&["restore", "--apply"])
        .env("NRG_STATE_DIR", dir.path())
        .assert()
        .success();
    for dest in ["default", "stage"] {
        p.cmd(&["history", "app", "--dest", dest])
            .env("NRG_STATE_DIR", dir.path())
            .assert()
            .success()
            .stdout(predicates::str::contains("hidden-image"));
    }
    for path in ["state.json", "state.json.bak"] {
        assert!(fs::read_to_string(dir.path().join(path))
            .unwrap()
            .starts_with("ENC["));
    }
}

#[test]
fn v050_snapshots_and_dashboard_work_offline() {
    let p = Project::new("");
    p.seed(true);
    let mut data = p.state();
    data["app.history"]=json!(json!({
        "entries":[{"id":7,"version":"v2","image":"app:v2","deployed_at":"then","hosts":["web1"],"runtime":"podman","config":"{}","migration":null}],
        "hosts":{"web1":{"current":7,"previous":null}}
    }).to_string());
    p.write(
        ".energize/state.json",
        &json!({"version":1,"data":data}).to_string(),
    );
    let output = p
        .cmd(&["dashboard", "app", "--once", "--offline"])
        .output()
        .unwrap();
    assert!(output.status.success());
    let text = String::from_utf8(output.stdout).unwrap();
    for word in ["web1", "podman", "OFFLINE", "PENDING", "app:v2"] {
        assert!(text.contains(word), "{text}");
    }
    assert!(!p.0.path().join("calls").exists());
    p.cmd(&["history", "app"])
        .assert()
        .success()
        .stdout(predicates::str::contains("#7"));
}

#[test]
fn validates_options_and_fails_closed_for_invalid_measurements() {
    for cfg in [
        "verification:#{duration:0,interval:1,command:\"check\"}",
        "verification:#{duration:10,interval:0,command:\"check\"}",
        "verification:#{duration:3,interval:4,command:\"check\"}",
        "verification:#{duration:10,interval:5,failures:3,command:\"check\"}",
        "verification:#{duration:10,interval:1,failures:0,command:\"check\"}",
        "verification:#{duration:10,interval:1,command:\"   \"}",
        "verification:#{duration:10,interval:1,command:\"check\",typo:1}",
        "metric:#{command:\"measure\",max:1,failures:2}",
        "metric:#{command:\"measure\",max:1,failures:0}",
        "parallelism:0",
        "parallelism:33",
        "metric:#{command:\"measure\"}",
        "metric:#{command:\"measure\", min:2,max:1}",
        "runtimes:#{web1:\"invalid\"}",
        "notify_webhook:\"literal\"",
    ] {
        let p = Project::new(&format!(
            r#"import "std/deploy" as d; d::deploy(["web1"],"app:v1","app",#{{{cfg}}});"#
        ));
        p.cmd(&["validate"]).assert().failure();
        assert!(!p.0.path().join("calls").exists());
    }
    for reading in ["NaN", "not a number", "inf", ""] {
        let p = Project::new(
            r#"import "std/deploy" as d; d::deploy(["web1"],"app:v1","app",#{skip_build:true,skip_push:true,metric:#{command:"measure",max:1}});"#,
        );
        p.write("reading-web1", reading);
        p.cmd(&["exec"])
            .assert()
            .failure()
            .stderr(predicates::str::contains("Invalid metric"));
        assert!(p.state()["app.history"].is_null());
    }
}

#[test]
fn failure_waits_for_the_slower_worker_before_unwinding() {
    let p = Project::new(
        r#"import "std/deploy" as d; d::deploy(["web1","web2","web3"],"app:v1","app",#{
        skip_build:true,skip_push:true,parallelism:2,pre_deploy_cmd:"race",
        pre_deploy:"migrate",pre_deploy_undo:"undo"
    });"#,
    );
    p.cmd(&["exec"])
        .assert()
        .failure()
        .stderr(predicates::str::contains(
            "Pre-deploy command failed on web1",
        ));
    let trace = p.read("trace");
    let start = trace
        .find("web2 docker run -d --restart unless-stopped --name 'app-web-")
        .unwrap();
    let rm = trace.find("web2 docker rm -f 'app-web-").unwrap();
    let undo = trace.find("web1 docker run --rm 'app:v1' undo").unwrap();
    assert!(start < rm && rm < undo, "{trace}");
    assert!(!trace.contains("web3 race"));
    assert!(p.state()["app.transition.web2"].is_null());
}

#[test]
fn webhook_covers_success_and_failure_without_leaking_secret_or_breaking_deploy() {
    use std::{
        io::{BufRead, BufReader, Read, Write},
        net::TcpListener,
        time::Duration,
    };
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let url = format!("http://{}/private-hook", listener.local_addr().unwrap());
    let p = Project::new(
        r#"import "std/deploy" as d;
    fn ship(tag) {
        d::deploy(["web1"],"app:"+tag,"app",#{skip_build:true,skip_push:true,
            notify_webhook:secret("HOOK"),envs:#{KEY:secret("KEY")},batch_check:if tag=="bad" {"canary-fail"} else {""}});
    }"#,
    );
    let command = |args: &[&str]| {
        let mut c = p.cmd(args);
        c.env("NRG_SECRET_HOOK", &url)
            .env("NRG_SECRET_KEY", "sensitive-value");
        c
    };
    let plan = command(&["run", "ship", "good", "--dry-run", "--json"])
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&plan.stdout);
    assert!(
        plan.status.success() && text.contains("POST ***") && !text.contains("private-hook"),
        "{text}"
    );
    assert!(listener.accept().is_err());
    for (tag, status) in [("good", "succeeded"), ("bad", "failed")] {
        let read = std::thread::spawn({
            let listener = listener.try_clone().unwrap();
            move || {
                let stream = (0..500)
                    .find_map(|_| match listener.accept() {
                        Ok((socket, _)) => Some(socket),
                        Err(_) => {
                            std::thread::sleep(Duration::from_millis(20));
                            None
                        }
                    })
                    .expect("webhook missing");
                stream.set_nonblocking(false).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut reader = BufReader::new(stream);
                let mut len = 0;
                loop {
                    let mut line = String::new();
                    assert!(reader.read_line(&mut line).unwrap() > 0);
                    if line.trim().is_empty() {
                        break;
                    }
                    if let Some(size) = line.to_lowercase().strip_prefix("content-length:") {
                        len = size.trim().parse().unwrap();
                    }
                }
                let mut body = vec![0; len];
                reader.read_exact(&mut body).unwrap();
                reader
                    .get_mut()
                    .write_all(b"HTTP/1.1 503 Unavailable\r\nContent-Length: 0\r\n\r\n")
                    .unwrap();
                serde_json::from_slice::<Value>(&body).unwrap()
            }
        });
        let result = command(&["run", "ship", tag]).output().unwrap();
        assert_eq!(
            result.status.success(),
            tag == "good",
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        let body = read.join().unwrap();
        assert_eq!(body["operation"], "deploy");
        assert_eq!(body["status"], status);
        assert!(!body.to_string().contains("sensitive-value"));
        assert!(!String::from_utf8_lossy(&result.stderr).contains("private-hook"));
    }
    assert!(!p.read(".energize/state.json").contains("private-hook"));
}

const WINDOW: &str = r#"import "std/deploy" as d;
    fn ship() {
        d::deploy(["web1","web2"],"app:v3","app",#{
            skip_build:true,skip_push:true,canary:1,
            verification:#{duration:3,interval:1,failures:2,command:"check-window"}
        });
    }"#;

#[test]
fn verification_waits_for_the_fleet_resets_streaks_and_precedes_cleanup() {
    let p = Project::new(WINDOW);
    p.write("check-window-web1", "fail\nok\nfail\n");
    p.write("check-window-web2", "ok\nfail\nok\n");
    let start = std::time::Instant::now();
    p.cmd(&["run", "ship"]).assert().success();
    assert!(start.elapsed() >= std::time::Duration::from_secs(3));
    let calls = p.read("trace");
    assert_eq!(calls.matches("check-window").count(), 6);
    assert!(calls.find("web2 docker run -d").unwrap() < calls.find("check-window").unwrap());
    assert!(calls.rfind("check-window").unwrap() < calls.find("docker rename").unwrap());
    assert!(!p.read(".energize/state.json").contains("check-window"));
    assert_eq!(p.state()["app.image"], "app:v3");
}

#[test]
fn verification_failure_reverts_the_canary_and_last_batch() {
    let p = Project::new(WINDOW);
    p.seed(false);
    p.write("check-window-web1", "ok\nfail\nfail\n");
    p.write("check-window-web2", "ok\nok\nok\n");
    p.cmd(&["run", "ship"])
        .assert()
        .failure()
        .stderr(predicates::str::contains("Verification failed on web1"));
    let trace = p.read("trace");
    for h in ["web1", "web2"] {
        assert!(trace.contains(&format!("{h} docker rm -f 'app-web-v3-")));
        assert!(p.state()[format!("app.transition.{h}")].is_null());
    }
    assert_eq!(p.state()["app.image"], "app:v2");
    assert!(!trace.contains("docker rename"));
}

#[test]
fn verification_timeout_aborts_and_dry_run_never_executes_or_waits() {
    let p = Project::new(
        &WINDOW
            .replace("duration:3", "duration:1")
            .replace("failures:2", "failures:1"),
    );
    let o = p
        .cmd(&["run", "ship", "--dry-run", "--json"])
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    assert_eq!(
        String::from_utf8_lossy(&o.stdout)
            .matches("check-window")
            .count(),
        2
    );
    assert!(!p.read("calls").contains("check-window"));
    p.write("check-window-web1", "hang\n");
    let start = std::time::Instant::now();
    p.cmd(&["run", "ship"])
        .assert()
        .failure()
        .stderr(predicates::str::contains("Verification"));
    assert!(start.elapsed() < std::time::Duration::from_secs(10));
    assert!(p.state()["app.image"].is_null());
    assert!(p.read("trace").contains("docker rm -f 'app-web-v3-"));
}

#[test]
fn metric_failures_must_be_consecutive_and_per_host() {
    let p = Project::new(
        r#"import "std/deploy" as d;
        d::deploy(["web1","web2"],"app:v3","app",#{skip_build:true,skip_push:true,
        metric:#{command:"measure-series",samples:3,failures:2,max:0.1}});"#,
    );
    p.write("measure-series-web1", "1\n0\n1\n");
    p.write("measure-series-web2", "0\n1\n0\n");
    p.cmd(&["exec"]).assert().success();
    let history: Value = serde_json::from_str(p.state()["app.history"].as_str().unwrap()).unwrap();
    assert_eq!(
        history["entries"][0]["metrics"]["web1"],
        json!([1.0, 0.0, 1.0])
    );
    p.write("trace", "");
    p.write("measure-series-web2", "1\n1\n0\n");
    p.cmd(&["exec"])
        .assert()
        .failure()
        .stderr(predicates::str::contains(
            "Metric outside allowed range on web2",
        ));
    assert_eq!(p.read("trace").matches("web2 measure-series").count(), 2);
}

#[test]
fn reconcile_checks_candidate_runtime_even_when_old_release_is_healthy() {
    let p = Project::new("");
    p.seed(false);
    let mut data = p.state();
    let key = "app.transition.web1";
    let mut t = json!({"runtime":"podman","old_target":"localhost:13000","new_name":"app-web-v3-13001","new_port":13001,"image":"app:v3"});
    data[key] = json!(t.to_string());
    p.write(
        ".energize/state.json",
        &json!({"version":1,"data":data}).to_string(),
    );
    p.write("orphan", &p.read("inspect").replace("v2", "v3"));
    let args = ["reconcile", "app", "--apply"];
    p.cmd(&args).assert().failure();
    assert!(p.state()[key].is_string());
    assert!(p.read("trace").contains("'podman' inspect"));
    t["runtime"] = json!("unsafe runtime");
    data[key] = json!(t.to_string());
    p.write(
        ".energize/state.json",
        &json!({"version":1,"data":data}).to_string(),
    );
    p.cmd(&args).assert().failure();
    assert!(!p.read("trace").contains("unsafe runtime"));
    t["runtime"] = json!("podman");
    data[key] = json!(t.to_string());
    p.write(
        ".energize/state.json",
        &json!({"version":1,"data":data}).to_string(),
    );
    fs::remove_file(p.0.path().join("orphan")).unwrap();
    p.cmd(&args).assert().success();
    assert!(p.state()[key].is_null());
}

#[test]
fn retry_verifies_committed_batches_and_only_switches_remaining_hosts() {
    let source = r#"import "std/deploy" as d;
      fn ship() { d::deploy(["web1","web2"],"app:v2","app",#{
        skip_build:true,skip_push:true,resume_id:"build-938",batch_size:1,
        metric:#{command:"measure",max:0.1}
      }); }"#;
    let p = Project::new(source);
    p.write("reading-web1", "0");
    p.write("reading-web2", "1");
    let run = ["run", "ship"];
    p.cmd(&run)
        .assert()
        .failure()
        .stderr(predicates::str::contains(
            "Metric outside allowed range on web2",
        ));
    assert_eq!(p.state()["app.target.web1"], "localhost:13000");
    assert!(p.state()["app.target.web2"].is_null());
    p.write(
        "inspect",
        r#"true|healthy|app:v2|{"3000/tcp":[{"HostIp":"127.0.0.1","HostPort":"13000"}]}"#,
    );
    p.write("route",r#"{"@id":"app","handle":[{"handler":"reverse_proxy","upstreams":[{"dial":"localhost:13000"}]}]}"#);
    p.write("reading-web2", "0");
    p.write("trace", "");
    for changed in [
        source.replace("app:v2", "app:v3"),
        source.replace("batch_size:1", "batch_size:1,domain:\"different\""),
        source.replace("batch_size:1", "batch_size:1,runtimes:#{web1:\"podman\"}"),
    ] {
        p.write("Energize.rhai", &changed);
        p.cmd(&run).assert().failure();
    }
    p.write("Energize.rhai", source);
    let route = p.read("route");
    p.write("route", &route.replace("13000", "13001"));
    p.cmd(&run)
        .assert()
        .failure()
        .stderr(predicates::str::contains(
            "Cannot verify deployment checkpoint",
        ));
    assert!(!p.read("trace").contains("docker run"));
    p.write("route", &route);
    p.cmd(&run).assert().success();
    let trace = p.read("trace");
    assert!(!trace.contains("web1 docker pull"));
    assert!(trace.contains("web2 docker run -d"));
    assert_eq!(p.state()["app.target.web2"], "localhost:13000");
    p.write("trace", "");
    p.cmd(&run).assert().success();
    assert!(!p.read("trace").contains("docker run"));
    assert!(!p.read("trace").contains("docker pull"));
}

#[test]
fn diff_compares_retained_releases_without_disclosing_private_configuration() {
    let p = Project::new(
        r#"import "std/deploy" as d;
        fn ship(tag) { d::deploy(["web1"],"app:"+tag,"app",#{skip_build:true,skip_push:true,
                envs:#{PRIVATE_KEY:"never-show-"+tag}, pre_deploy_cmd:"hidden-command-"+tag}); }"#,
    );
    for v in ["v1", "v2"] {
        p.cmd(&["run", "ship", v]).assert().success();
    }
    let out = p.cmd(&["diff", "app", "--json"]).output().unwrap();
    assert!(out.status.success());
    let diff: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        diff["changes"]["image"],
        json!({"from":"app:v1","to":"app:v2"})
    );
    assert_eq!(diff["changed_config"], json!(["envs", "pre_deploy_cmd"]));
    let text = diff.to_string();
    for hidden in ["PRIVATE_KEY", "never-show", "hidden-command"] {
        assert!(!text.contains(hidden));
    }
    p.cmd(&["diff", "app", "v2", "#1"])
        .assert()
        .success()
        .stdout(predicates::str::contains("#2 → #1"));
    p.cmd(&["diff", "app", "#55"]).assert().failure();
    p.cmd(&["diff", "app", "--dest", "staging"])
        .assert()
        .failure();
}

#[test]
fn runtime_change_keeps_old_engine_in_journal_until_verified_absent() {
    let p = Project::new(
        r#"import "std/deploy" as d;
        d::deploy(["web1"], "app:v3","app",#{skip_build:true,skip_push:true});"#,
    );
    p.seed(false);
    let mut data = p.state();
    data["app.runtime.cmd"] = json!("podman");
    p.write(
        ".energize/state.json",
        &json!({"version":1,"data":data}).to_string(),
    );
    p.cmd(&["exec"]).assert().success();
    let transition: Value =
        serde_json::from_str(p.state()["app.transition.web1"].as_str().unwrap()).unwrap();
    assert_eq!(transition["previous_runtime"], "podman");
    assert_eq!(transition["runtime"], "docker");
    p.write("inspect", &p.read("inspect").replace("v2", "v3"));
    let ssh = p.read("ssh");
    p.write(
        "ssh",
        &ssh.replace("echo 'No such object: absent' >&2; exit 1", "cat inspect"),
    );
    let args = ["reconcile", "app", "--apply"];
    p.cmd(&args).assert().failure();
    assert!(p.state()["app.transition.web1"].is_string());
    p.write("ssh", &ssh);
    p.cmd(&args).assert().success();
    assert!(p.state()["app.transition.web1"].is_null());
}

#[test]
fn interrupted_window_releases_locks_and_compensates_without_waiting_for_next_poll() {
    use std::{
        process::Stdio,
        time::{Duration, Instant},
    };
    let p = Project::new(&WINDOW.replace(
        "duration:3,interval:1,failures:2",
        "duration:60,interval:30",
    ));
    p.write("check-window-web1", "ok\n");
    p.write("check-window-web2", "ok\n");
    let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_nrg"))
        .args(["run", "ship"])
        .current_dir(p.0.path())
        .env(
            "PATH",
            format!(
                "{}:{}",
                p.0.path().display(),
                std::env::var("PATH").unwrap()
            ),
        )
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let wait = |child: &mut std::process::Child, ready: &dyn Fn() -> bool| {
        let start = Instant::now();
        while !ready() && child.try_wait().unwrap().is_none() {
            if start.elapsed() > Duration::from_secs(10) {
                let _ = child.kill();
                child.wait().unwrap();
                panic!("deployment did not reach expected state");
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    };
    wait(&mut child, &|| {
        fs::read_to_string(p.0.path().join("trace"))
            .unwrap_or_default()
            .contains("web2 check-window")
    });
    assert!(child.try_wait().unwrap().is_none());
    std::thread::sleep(Duration::from_millis(100));
    unsafe {
        assert_eq!(libc::kill(child.id() as i32, libc::SIGTERM), 0);
    }
    wait(&mut child, &|| false);
    assert!(!child.wait().unwrap().success());
    let trace = p.read("trace");
    for h in ["web1", "web2"] {
        assert!(trace.contains(&format!("{h} docker rm -f 'app-web-v3-")));
        assert!(trace.contains(&format!("{h} if [ \"$(cat ")));
        assert!(p.state()[format!("app.transition.{h}")].is_null());
    }
    assert!(p.state()["app.image"].is_null());
}
