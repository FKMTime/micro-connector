use anyhow::{Result, anyhow};
use reqwest::StatusCode;

mod structs;

const GITHUB_API_URL: &str = "https://api.github.com";
const GH_OWNER: &str = "FKMTime";
const REPOS: &[&str] = &["firmware", "staff-at-firmware"];

/// Assets of the latest release of every repo in `REPOS` that could be read.
///
/// A repo that fails (private without a token, rate limit, network error) is logged and skipped,
/// so it can't stop the others from updating. Set `GITHUB_TOKEN` to read private repos.
pub async fn get_releases(client: &reqwest::Client) -> Result<Vec<structs::ReleaseAssetItem>> {
    let token = std::env::var("GITHUB_TOKEN")
        .ok()
        .filter(|t| !t.trim().is_empty());

    let mut assets = Vec::new();
    let mut failed = 0;
    for repo in REPOS {
        match get_repo_release_assets(client, repo, token.as_deref()).await {
            Ok(repo_assets) => assets.extend(repo_assets),
            Err(e) => {
                tracing::warn!("Skipping firmware releases of {GH_OWNER}/{repo}: {e:#}");
                failed += 1;
            }
        }
    }

    if failed == REPOS.len() {
        return Err(anyhow!("Couldn't read releases of any firmware repo"));
    }

    Ok(assets)
}

async fn get_repo_release_assets(
    client: &reqwest::Client,
    repo: &str,
    token: Option<&str>,
) -> Result<Vec<structs::ReleaseAssetItem>> {
    let url = format!("{GITHUB_API_URL}/repos/{GH_OWNER}/{repo}/releases");
    let mut req = client
        .get(&url)
        .header("Accept", "application/vnd.github+json");
    if let Some(token) = token {
        req = req.bearer_auth(token);
    }

    let res = req.send().await?;
    let status = res.status();
    let body = res.text().await?;
    parse_latest_release_assets(status, &body)
}

fn parse_latest_release_assets(
    status: StatusCode,
    body: &str,
) -> Result<Vec<structs::ReleaseAssetItem>> {
    if !status.is_success() {
        let message = serde_json::from_str::<serde_json::Value>(body)
            .ok()
            .and_then(|v| v.get("message")?.as_str().map(str::to_string))
            .unwrap_or_default();
        return Err(anyhow!("GitHub answered {}: {message}", status.as_u16()));
    }

    let releases: Vec<structs::GithubRelease> = serde_json::from_str(body)?;
    let latest = releases
        .first()
        .ok_or_else(|| anyhow!("No releases found"))?;

    Ok(latest
        .assets
        .iter()
        .map(|x| structs::ReleaseAssetItem {
            name: x.name.to_string(),
            download_url: x.browser_download_url.to_string(),
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn release_json(tag: &str, asset: &str) -> String {
        format!(
            r#"{{"url":"u","assets_url":"a","id":1,"tag_name":"{tag}","target_commitish":"master",
            "name":"{tag}","draft":false,"prerelease":false,"assets":[{{"url":"u","id":2,
            "name":"{asset}","content_type":"application/octet-stream","size":10,
            "browser_download_url":"https://example.com/{asset}"}}]}}"#
        )
    }

    #[test]
    fn returns_the_assets_of_the_latest_release() {
        let body = format!(
            "[{},{}]",
            release_json("v9.9.2", "v4_STATION_v9.9.2.bin"),
            release_json("v9.9.1", "v4_STATION_v9.9.1.bin")
        );

        let assets = parse_latest_release_assets(StatusCode::OK, &body).unwrap();

        assert_eq!(assets.len(), 1);
        assert_eq!(assets[0].name, "v4_STATION_v9.9.2.bin");
        assert_eq!(
            assets[0].download_url,
            "https://example.com/v4_STATION_v9.9.2.bin"
        );
    }

    #[test]
    fn a_private_repo_without_a_token_is_an_error_naming_the_status() {
        let body = r#"{"message":"Not Found","documentation_url":"https://docs.github.com","status":"404"}"#;

        let err = parse_latest_release_assets(StatusCode::NOT_FOUND, body).unwrap_err();

        assert_eq!(err.to_string(), "GitHub answered 404: Not Found");
    }

    #[test]
    fn a_repo_without_releases_is_an_error() {
        let err = parse_latest_release_assets(StatusCode::OK, "[]").unwrap_err();

        assert_eq!(err.to_string(), "No releases found");
    }
}
