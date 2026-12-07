//! Checks GitHub Releases for a newer version of Maverick.

use serde_json::Value;

use crate::http;

pub const LATEST_RELEASE_URL: &str = "https://api.github.com/repos/krishmula/maverick/releases/latest";

/// A newer stable release available on GitHub.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Release {
    pub version: String,
    pub url: String,
}

/// Parses a stable `MAJOR.MINOR.PATCH` version (with an optional leading `v`).
/// Pre-release tags such as `v0.11.0-rc.1` return `None`.
pub fn parse_version(tag: &str) -> Option<(u64, u64, u64)> {
    let trimmed = tag.trim().strip_prefix('v').unwrap_or(tag.trim());
    let mut parts = trimmed.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch = parts.next()?.parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch))
}

/// True when `latest` is a higher stable semantic version than `current`.
pub fn is_newer(current: &str, latest: &str) -> bool {
    match (parse_version(current), parse_version(latest)) {
        (Some(current), Some(latest)) => latest > current,
        _ => false,
    }
}

/// Reads the GitHub Releases API reply and returns a `Release` when it is a newer stable release.
pub fn parse_latest(current: &str, body: &Value) -> Option<Release> {
    if body["draft"].as_bool() == Some(true) || body["prerelease"].as_bool() == Some(true) {
        return None;
    }
    let tag = body["tag_name"].as_str()?;
    let url = body["html_url"].as_str()?.trim();
    if url.is_empty() || !is_newer(current, tag) {
        return None;
    }
    let version = tag.trim().strip_prefix('v').unwrap_or(tag.trim()).to_owned();
    Some(Release {
        version,
        url: url.to_owned(),
    })
}

/// Checks GitHub Releases once. Network failures or rate limits quietly return `None`.
pub async fn check(current: &str) -> Option<Release> {
    let reply = http::get(
        "GitHub",
        LATEST_RELEASE_URL,
        &[("Accept", "application/vnd.github+json"), ("User-Agent", "Maverick")],
    )
    .await
    .ok()?;
    parse_latest(current, &reply)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn stable_versions_compare_numerically() {
        assert!(is_newer("0.10.3", "v0.10.4"));
        assert!(is_newer("0.9.9", "v0.10.0"));
        assert!(!is_newer("0.10.3", "v0.10.3"));
        assert!(!is_newer("0.10.3", "v0.10.2"));
        assert!(!is_newer("0.10.3", "v0.11.0-rc.1"));
    }

    #[test]
    fn parse_latest_ignores_drafts_prereleases_and_same_version() {
        let newer = json!({
            "tag_name": "v0.11.0",
            "html_url": "https://github.com/krishmula/maverick/releases/tag/v0.11.0",
            "draft": false,
            "prerelease": false,
        });
        assert_eq!(
            parse_latest("0.10.3", &newer),
            Some(Release {
                version: "0.11.0".into(),
                url: "https://github.com/krishmula/maverick/releases/tag/v0.11.0".into(),
            })
        );
        assert_eq!(parse_latest("0.11.0", &newer), None);

        let draft = json!({
            "tag_name": "v0.12.0",
            "html_url": "https://github.com/krishmula/maverick/releases/tag/v0.12.0",
            "draft": true,
            "prerelease": false,
        });
        assert_eq!(parse_latest("0.10.3", &draft), None);

        let pre = json!({
            "tag_name": "v0.12.0",
            "html_url": "https://github.com/krishmula/maverick/releases/tag/v0.12.0",
            "draft": false,
            "prerelease": true,
        });
        assert_eq!(parse_latest("0.10.3", &pre), None);
    }
}
