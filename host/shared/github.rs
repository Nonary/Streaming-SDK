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
    // A channel is a fixed tag, never a user-selected redirect target.
    let fixed = request
        .split_once("/releases/download/")
        .and_then(|(repo, tail)| {
            let (tag, asset) = tail.split_once('/')?;
            if matches!(
                tag,
                "process-v1-pre-release-linux-x64" | "process-v1-pre-release-windows-x64"
            ) {
                return (repo.eq_ignore_ascii_case("https://github.com/Nonary/Tsuki-Modules")
                    && matches!(asset, "generation.v1" | "image.bin"))
                .then_some((repo, asset));
            }
            matches!(
                tag,
                "modules-pre-release"
                    | "modules-stable"
                    | "host-v1-linux-x64"
                    | "host-v1-windows-x64"
            )
            .then_some((repo, asset))
        });
    if fixed.is_some()
        && (from != request || !to.starts_with("https://release-assets.githubusercontent.com/"))
    {
        return false;
    }
    let Some((repo, asset)) = fixed.or_else(|| request.split_once("/releases/latest/download/"))
    else {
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
    for channel in [
        "modules-stable",
        "modules-pre-release",
        "host-v1-linux-x64",
        "host-v1-windows-x64",
    ] {
        let url =
            format!("https://github.com/example/test/releases/download/{channel}/latest.json");
        assert!(release_redirect(&url, &url, asset));
        assert!(!release_redirect(&url, &url, tag));
        assert!(!release_redirect(
            &url,
            &url,
            "https://release-assets.githubusercontent.com.evil.test/x"
        ));
    }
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

#[cfg(test)]
#[test]
fn process_feeds_only_redirect_exact_tsuki_assets_once() {
    let cdn = "https://release-assets.githubusercontent.com/assets/123?token=example";
    for platform in ["linux-x64", "windows-x64"] {
        let base = format!(
            "https://github.com/Nonary/Tsuki-Modules/releases/download/process-v1-pre-release-{platform}"
        );
        for name in ["generation.v1", "image.bin"] {
            let url = format!("{base}/{name}");
            assert!(release_redirect(&url, &url, cdn));
            assert!(!release_redirect(&url, cdn, cdn));
            assert!(!release_redirect(
                &url,
                &url,
                "https://release-assets.githubusercontent.com.invalid/x"
            ));
            for other in [
                url.replace("Nonary", "another"),
                url.replace("pre-release", "stable"),
                url.replace(platform, "macos"),
                format!("{url}.other"),
            ] {
                assert!(!release_redirect(&other, &other, cdn));
            }
        }
    }
}
