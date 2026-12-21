// Deploy a directory release through an existing unit that runs root/current.
// Unit provisioning and permissions stay with the host administrator.
import "std/release" as release;

private fn options(unit, cfg) {
    if !unit.ends_with(".service") || unit.len() <= 8 || unit.starts_with("-") || unit.starts_with(".") {
        throw "Expected a named systemd .service unit";
    }
    for ch in unit.chars() {
        if !(ch >= 'a' && ch <= 'z') && !(ch >= 'A' && ch <= 'Z') &&
           !(ch >= '0' && ch <= '9') && !".@_-".contains(ch) {
            throw "Invalid systemd unit name";
        }
    }
    for key in cfg.keys() {
        if !["prepare", "build", "migrate", "health", "env", "keep", "timeout_secs", "user", "sudo"].contains(key) {
            throw "Unknown systemd release option " + key;
        }
    }
    let user = if cfg.contains("user") { cfg.user } else { false };
    let sudo = if cfg.contains("sudo") { cfg.sudo } else { false };
    if type_of(user) != "bool" || type_of(sudo) != "bool" || (user && sudo) {
        throw "Choose either user or sudo for systemd";
    }
    let ctl = if sudo { "sudo -n systemctl" } else if user { "systemctl --user" } else { "systemctl" };
    ctl += " --no-ask-password ";
    let name = sh_quote(unit);
    cfg.activate = ctl + "restart " + name;
    cfg.deactivate = ctl + "stop " + name;
    let check = ctl + "is-active --quiet " + name;
    if cfg.contains("health") {
        if type_of(cfg.health) != "string" || cfg.health == "" { throw "Expected a health command"; }
        check += " && (\n" + cfg.health + "\n)";
    }
    cfg.health = check;
    cfg
}

fn deploy(host, root, version, unit, cfg) {
    release::deploy(host, root, version, options(unit, cfg))
}

fn rollback(host, root, version, unit, cfg) {
    release::rollback(host, root, version, options(unit, cfg))
}
