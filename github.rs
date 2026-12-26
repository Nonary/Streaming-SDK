//! GitHub source identities and fixed release asset paths.
/// GitHub accounts and repositories are case insensitive. Refs and paths are not.
pub fn canonical(url: &str) -> Option<String> {
    if url.len() > 512 {
        return None;
    }
    let mut parts = url.strip_prefix("https://github.com/")?.split('/');
    let (owner, repo) = (parts.next()?, parts.next()?);
    let segment = |s: &str| {
        !matches!(s, "" | "." | "..")
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
    };
    if !segment(owner)
        || owner.len() > 39
        || owner.contains(['_', '.'])
        || owner.starts_with('-')
        || owner.ends_with('-')
        || !segment(repo)
        || repo.len() > 100
        || repo.to_ascii_lowercase().ends_with(".git")
    {
        return None;
    }
    let mut id = format!(
        "https://github.com/{}/{}",
        owner.to_ascii_lowercase(),
        repo.to_ascii_lowercase()
    );
    let tail: Vec<_> = parts.collect();
    if !tail.is_empty() {
        if tail.len() < 3
            || tail[0] != "blob"
            || !tail[1..].iter().all(|s| segment(s))
            || !tail.last()?.ends_with(".json")
        {
            return None;
        }
        id.push('/');
        id.push_str(&tail.join("/"));
    }
    Some(id)
}

pub fn repository(url: &str) -> &str {
    url.split_once("/blob/").map_or(url, |p| p.0)
}

/// Only the two hops of an explicit GitHub release asset request are allowed.
/// An ordinary HTTPS index never opts in to redirects.
pub fn release_redirect(request: &str, from: &str, to: &str) -> bool {
    let Some((repo, asset)) = request.split_once("/releases/latest/download/") else {
        return false;
    };
    if canonical(repo).is_none()
        || repository(repo) != repo
        || asset.is_empty()
        || !asset
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        || !to.bytes().all(|b| b.is_ascii_graphic())
        || to.contains(['#', '\\'])
        || to.len() > 8192
    {
        return false;
    }
    if to.starts_with("https://release-assets.githubusercontent.com/") {
        return from.starts_with("https://github.com/");
    }
    let Some(tag) = to
        .strip_prefix(repo)
        .and_then(|s| s.strip_prefix("/releases/download/"))
        .and_then(|s| s.strip_suffix(asset))
        .and_then(|s| s.strip_suffix('/'))
    else {
        return false;
    };
    from == request
        && !matches!(tag, "" | "." | "..")
        && tag
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
}

#[cfg(test)]
#[test]
fn github_release_download_does_not_enable_general_redirects() {
    let req = "https://github.com/example/test/releases/latest/download/index.json";
    let tag = "https://github.com/example/test/releases/download/v1.2/index.json";
    let asset = "https://release-assets.githubusercontent.com/assets/123?token=example";
    assert!(release_redirect(req, req, tag));
    assert!(release_redirect(req, tag, asset));
    for url in [
        "https://github.com/example/other/releases/download/v1.2/index.json",
        "https://release-assets.githubusercontent.com.example.org/a",
        "https://github.com/example/test/releases/download/../index.json",
        "https://github.com/example/test/releases/download/v1.2/other.json",
    ] {
        assert!(!release_redirect(req, req, url));
    }
    assert!(!release_redirect(
        "https://example.com/index.json",
        req,
        asset
    ));
}
