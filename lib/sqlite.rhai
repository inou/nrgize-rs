// Run from the Onrush app directory with rush on PATH. The SQLite backup
// API sees committed WAL pages. Rehearsal migrates a private copy.
private fn file(path) {
    if type_of(path) != "string" || path == "" || path.starts_with("-") {
        throw "Expected a SQLite file path";
    }
    sh_quote(path)
}

private fn run(command) {
    let result = local_exec("umask 077 && rush db " + command);
    if !result.ok { throw "SQLite operation failed: " + command; }
}

fn backup(destination) {
    let path = file(destination);
    run("backup " + path);
    run("rehearse " + path);
}

fn restore(snapshot, destination) {
    run("restore " + file(snapshot) + " --to " + file(destination));
}
