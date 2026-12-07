use std::{cmp::Ordering, process::Command};

use anyhow::{Context, Result, ensure};
use semver::Version;
use serde::Deserialize;

const LATEST_RELEASE: &str = "https://api.github.com/repos/P1oN/elite-studio/releases/latest";
const RELEASE_DOWNLOADS: &str = "https://github.com/P1oN/elite-studio/releases/download";
const MACOS_INSTALLER: &str = "Elite-Studio-macos-arm64.dmg";
const MACOS_ARCHIVE: &str = "Elite-Studio-macos-arm64.zip";

#[derive(Debug)]
pub(crate) struct Update {
    pub(crate) version: Version,
    pub(crate) download_url: String,
}

#[derive(Deserialize)]
struct Release {
    tag_name: String,
    draft: bool,
    prerelease: bool,
    assets: Vec<Asset>,
}

#[derive(Deserialize)]
struct Asset {
    name: String,
    state: String,
    browser_download_url: String,
}

pub(crate) fn check() -> Result<Option<Update>> {
    let output = Command::new("/usr/bin/curl")
        .args([
            "-q",
            "--fail",
            "--silent",
            "--max-time",
            "8",
            "--max-filesize",
            "524288",
            "--proto",
            "=https",
            "--header",
            "Accept: application/vnd.github+json",
            "--user-agent",
            concat!("Elite-Studio/", env!("CARGO_PKG_VERSION")),
            LATEST_RELEASE,
        ])
        .env_clear()
        .output()
        .context("Could not contact GitHub Releases")?;
    ensure!(
        output.status.success(),
        "GitHub request failed ({})",
        output.status
    );
    let installed = Version::parse(env!("CARGO_PKG_VERSION"))?;
    find_update(&output.stdout, &installed)
}

fn find_update(response: &[u8], installed: &Version) -> Result<Option<Update>> {
    let release: Release = serde_json::from_slice(response).context("Invalid GitHub release")?;
    if release.draft || release.prerelease {
        return Ok(None);
    }
    let version = release
        .tag_name
        .strip_prefix('v')
        .context("GitHub release has no version tag")?
        .parse::<Version>()?;
    if !version.pre.is_empty() || version.cmp_precedence(installed) != Ordering::Greater {
        return Ok(None);
    }

    let download_url = [MACOS_INSTALLER, MACOS_ARCHIVE]
        .into_iter()
        .find_map(|name| {
            let url = format!("{RELEASE_DOWNLOADS}/{}/{name}", release.tag_name);
            release
                .assets
                .iter()
                .any(|asset| {
                    asset.name == name
                        && asset.state == "uploaded"
                        && asset.browser_download_url == url
                })
                .then_some(url)
        })
        .context("GitHub release has no macOS download")?;

    Ok(Some(Update {
        version,
        download_url,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json, to_vec};

    fn release(tag: &str) -> Value {
        json!({
            "tag_name": tag,
            "draft": false,
            "prerelease": false,
            "assets": [{
                "name": MACOS_ARCHIVE,
                "state": "uploaded",
                "browser_download_url": format!("{RELEASE_DOWNLOADS}/{tag}/{MACOS_ARCHIVE}"),
            }],
        })
    }

    fn check_release(release: &Value) -> Result<Option<Update>> {
        find_update(&to_vec(release).unwrap(), &Version::new(0, 1, 2))
    }

    #[test]
    fn offers_the_newer_stable_mac_archive() {
        let update = check_release(&release("v0.1.10")).unwrap().unwrap();
        assert_eq!(update.version, Version::new(0, 1, 10));
        assert_eq!(
            update.download_url,
            format!("{RELEASE_DOWNLOADS}/v0.1.10/{MACOS_ARCHIVE}")
        );
    }

    #[test]
    fn prefers_the_installer_and_falls_back_to_the_zip() {
        let tag = "v0.1.10";
        let mut release = release(tag);
        let installer_url = format!("{RELEASE_DOWNLOADS}/{tag}/{MACOS_INSTALLER}");
        release["assets"].as_array_mut().unwrap().push(json!({
            "name": MACOS_INSTALLER,
            "state": "uploaded",
            "browser_download_url": installer_url,
        }));
        assert_eq!(
            check_release(&release).unwrap().unwrap().download_url,
            installer_url
        );

        release["assets"][1]["browser_download_url"] = json!("https://example.com/untrusted.dmg");
        assert_eq!(
            check_release(&release).unwrap().unwrap().download_url,
            format!("{RELEASE_DOWNLOADS}/{tag}/{MACOS_ARCHIVE}")
        );
    }

    #[test]
    fn ignores_older_current_and_unpublished_releases() {
        for tag in ["v0.1.1", "v0.1.2", "v0.1.2+rebuild", "v0.1.3-beta.1"] {
            assert!(check_release(&release(tag)).unwrap().is_none());
        }
        for flag in ["draft", "prerelease"] {
            let mut release = release("v0.1.3");
            release[flag] = json!(true);
            assert!(check_release(&release).unwrap().is_none());
        }
    }

    #[test]
    fn rejects_invalid_metadata_and_missing_or_mismatched_archives() {
        assert!(find_update(b"{}", &Version::new(0, 1, 2)).is_err());
        assert!(check_release(&release("v0.1.next")).is_err());

        for (field, value) in [
            ("name", "Elite-Studio-macos-intel.zip"),
            ("state", "starter"),
            ("browser_download_url", "https://example.com/untrusted.zip"),
        ] {
            let mut release = release("v0.1.3");
            release["assets"][0][field] = json!(value);
            assert!(check_release(&release).is_err());
        }
    }
}
