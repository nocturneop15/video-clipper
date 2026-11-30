//! Read-only check of the latest GitHub release. Nothing is stored.

use std::sync::Arc;
use std::time::Duration;

pub const REPO: &str = "nocturneop15/video-clipper";
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

pub fn latest_release() -> Result<(String, String), String> {
    let tls = native_tls::TlsConnector::new().map_err(|e| e.to_string())?;
    let agent = ureq::AgentBuilder::new()
        .tls_connector(Arc::new(tls))
        .timeout(Duration::from_secs(10))
        .build();
    let resp = agent
        .get(&format!("https://api.github.com/repos/{REPO}/releases/latest"))
        .set("Accept", "application/vnd.github+json")
        .set("User-Agent", &format!("VideoClipper/{VERSION}"))
        .call()
        .map_err(|e| e.to_string())?;
    let v: serde_json::Value = serde_json::from_reader(resp.into_reader()).map_err(|e| e.to_string())?;
    let tag = v["tag_name"].as_str().ok_or("no tag_name")?.to_string();
    let url = v["html_url"]
        .as_str()
        .map(|s| s.to_string())
        .unwrap_or_else(|| format!("https://github.com/{REPO}/releases/latest"));
    Ok((tag, url))
}

fn version_tuple(v: &str) -> Vec<u64> {
    let core = v.split('-').next().unwrap_or(v);
    let mut out: Vec<u64> = core
        .split(|c: char| !c.is_ascii_digit())
        .filter(|s| !s.is_empty())
        .take(4)
        .map(|s| s.parse().unwrap_or(0))
        .collect();
    while out.len() < 3 {
        out.push(0);
    }
    out
}

pub fn is_newer(tag: &str, current: &str) -> bool {
    version_tuple(tag) > version_tuple(current)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn compare() {
        assert!(!is_newer("v2.0.0", "2.0.0"));
        assert!(!is_newer("v2.0", "2.0.0"));
        assert!(!is_newer("1.9.9", "2.0.0"));
        assert!(is_newer("v2.0.1", "2.0.0"));
        assert!(is_newer("v2.1", "2.0.0"));
        assert!(is_newer("v3.0.0-beta", "2.0.0"));
    }

    /// Network test: what the app's update check sees right now.
    /// Run with VC_TEST_UPDATE=1 cargo test --release live_update_check -- --nocapture
    #[test]
    fn live_update_check() {
        if std::env::var("VC_TEST_UPDATE").is_err() {
            return;
        }
        match latest_release() {
            Ok((tag, url)) => {
                println!("latest release: {tag} ({url})");
                println!("this build {VERSION}: newer available = {}", is_newer(&tag, VERSION));
                println!("an older 1.1.0 build would offer the update: {}", is_newer(&tag, "1.1.0"));
            }
            Err(e) => println!("update check failed (handled, no crash): {e}"),
        }
    }
}
