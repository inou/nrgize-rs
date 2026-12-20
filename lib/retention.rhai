// extract_version(image) — the image TAG: the part after the last `:` that comes AFTER the last
// `/`, else "latest". Splitting on the last `:` of the WHOLE ref is wrong for a registry-with-port
// reference like `registry.example.com:5000/app` — that `:5000` is the registry port, not a tag,
// and would yield the invalid container-name fragment `5000/app` (issue #28). So we look at the
// last path segment only.
fn extract_version(image) {
    let segs = image.split("/");
    let last = segs[segs.len() - 1];      // e.g. "app:v2", "app", or "5000" is impossible here
    if last.contains(":") {
        let tagparts = last.split(":");
        tagparts[tagparts.len() - 1]
    } else {
        "latest"
    }
}

// extract_repo(image) — the bare repo (everything except the trailing `:<tag>` identified the
// same way extract_version identifies it), used by keep_images pruning to ask "what other
// tags of THIS SAME repo exist on the host?" A Docker/Podman image name's last path segment can
// contain at most one `:` (the tag separator) — the registry-host:port ambiguity extract_version
// documents is already resolved by only ever splitting the LAST `/`-segment.
fn extract_repo(image) {
    image = image.split("@")[0];
    let segs = image.split("/");
    let last = segs[segs.len() - 1];
    if last.contains(":") {
        let name = last.split(":")[0];
        let prefix = segs.extract(0..segs.len() - 1);
        if prefix.is_empty() { name } else { join(prefix, "/") + "/" + name }
    } else {
        image // no tag at all — the whole string is already the repo
    }
}

fn protected_tags(image, version, previous) {
    let tags = [version];
    if previous.contains("image") && extract_repo(previous.image) == extract_repo(image) {
        tags.push(previous.version);
    }
    tags
}
