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
for cmd do :; done
echo "$cmd" >> calls
case "$cmd" in
  *"docker pull 'app:v1'"*) echo "Digest: sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa" ;;
  *"docker images 'app'"*) printf 'v1|2025\nv2|2026\nv0|2024\n' ;;
  *"inspect"*'State.Health'*)
    case "$cmd" in
      *"'app-web'") cat inspect ;;
      *) echo 'No such object: stale' >&2; exit 1 ;;
    esac ;;
  *"/id/app"*) cat route 2>/dev/null || echo 200 ;;
  *"http_code"*) echo 200 ;;
  *"nc -z"*) exit 1 ;;
  *"mktemp -d"*) echo /tmp/envtest ;;
  *"envtest"*) cat >> payload ;;
  *"caddy.json"*) cat >/dev/null ;;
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
