use std::{fs, path::Path, process::Command};

use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::URL_SAFE};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tempfile::TempDir;
use url::Url;

use crate::{
    firmware_wire::{Component, MAX_PACKAGE_SIZE, Request, Version},
    transport,
};

const CATALOG: &str = "https://aka.ms/xboxaccessoriesfwcdnpcga";
const CDN: &str = "xbaccessories-bhf7bsbfgxdpbrg4.b02.azurefd.net";
const MAX_CATALOG_SIZE: u64 = 1024 * 1024;
const PACKAGE_PREFIX: &str = "DELP_045E_0B00_v_";

pub(crate) struct Comparison {
    directory: TempDir,
    request: Request,
    pub(crate) beta: bool,
    pub(crate) components: Vec<Component>,
}

impl Comparison {
    pub(crate) fn serial(&self) -> &str {
        &self.request.serial
    }

    pub(crate) fn version(&self) -> Version {
        self.request.version
    }

    pub(crate) fn would_downgrade(&self) -> bool {
        self.components
            .iter()
            .any(|component| component.installed > component.available)
    }

    pub(crate) fn can_install(&self) -> bool {
        !self.would_downgrade()
            && self
                .components
                .iter()
                .any(|component| component.installed < component.available)
    }

    pub(crate) fn progress_socket(&self) -> Result<std::os::unix::net::UnixDatagram> {
        let socket = std::os::unix::net::UnixDatagram::bind(
            self.directory
                .path()
                .join(crate::firmware_wire::PROGRESS_SOCKET),
        )?;
        socket.set_nonblocking(true)?;
        Ok(socket)
    }

    pub(crate) fn install(mut self) -> Result<Version> {
        ensure!(
            self.can_install(),
            "There is no newer compatible firmware to install"
        );
        let expected: Vec<_> = self
            .components
            .iter()
            .map(|component| Component {
                installed: component.available,
                ..component.clone()
            })
            .collect();
        self.request.approved = Some(self.components);
        let verified = transport::firmware(&self.request)?;
        // The UFU update order can change when components report new versions.
        ensure!(
            expected.len() == verified.len()
                && expected
                    .iter()
                    .all(|component| verified.contains(component)),
            "The controller did not report all expected firmware versions after restart"
        );
        Ok(self.request.version)
    }
}

#[derive(Deserialize)]
struct Catalog {
    #[serde(rename = "g")]
    group: String,
    #[serde(rename = "p")]
    base: Url,
    #[serde(rename = "d")]
    devices: Vec<Device>,
}

#[derive(Deserialize)]
struct Device {
    #[serde(rename = "__n", default)]
    model: String,
    id: String,
    #[serde(rename = "f", default)]
    files: Vec<Entry>,
}

#[derive(Deserialize)]
struct Entry {
    #[serde(rename = "__t", default)]
    channel: String,
    #[serde(rename = "p")]
    path: String,
}

struct Package {
    url: Url,
    sha256: [u8; 32],
    version: Version,
    beta: bool,
}

pub(crate) fn check(serial: String) -> Result<Comparison> {
    let directory = tempfile::Builder::new()
        .prefix("elite-firmware-")
        .rand_bytes(12)
        .tempdir_in("/private/tmp")?;
    let catalog_path = directory.path().join("catalog.json");
    let effective_url = fetch(CATALOG, &catalog_path, MAX_CATALOG_SIZE, true)?;
    ensure!(
        microsoft_cdn(&effective_url) && effective_url.path().starts_with("/accessories/M/"),
        "Unexpected Microsoft firmware catalog location"
    );
    let package = select_package(&fs::read(catalog_path)?)?;
    let package_path = directory.path().join("firmware.bin");
    fetch(package.url.as_str(), &package_path, MAX_PACKAGE_SIZE, false)?;
    let actual_hash: [u8; 32] = Sha256::digest(fs::read(&package_path)?).into();
    ensure!(
        actual_hash == package.sha256,
        "Microsoft firmware checksum mismatch"
    );
    let request = Request {
        path: package_path
            .to_str()
            .context("Invalid firmware staging path")?
            .to_owned(),
        sha256: hex::encode(package.sha256),
        version: package.version,
        serial,
        approved: None,
    };
    let components = transport::firmware(&request)?;
    ensure!(
        !components.is_empty(),
        "The controller did not report firmware versions"
    );
    Ok(Comparison {
        directory,
        request,
        beta: package.beta,
        components,
    })
}

fn fetch(url: &str, path: &Path, limit: u64, redirect: bool) -> Result<Url> {
    let mut curl = Command::new("/usr/bin/curl");
    curl.args([
        "-q",
        "--fail",
        "--silent",
        "--show-error",
        "--proto",
        "=https",
        "--proto-redir",
        "=https",
        "--connect-timeout",
        "8",
        "--max-time",
        "30",
        "--max-filesize",
    ])
    .arg(limit.to_string());
    if redirect {
        curl.args(["--location", "--max-redirs", "3"]);
    }
    let output = curl
        .args(["--write-out", "%{url_effective}", "--output"])
        .arg(path)
        .arg(url)
        .env_clear()
        .output()
        .context("Could not contact Microsoft's firmware catalog")?;
    ensure!(
        output.status.success() && (1..=limit).contains(&fs::metadata(path)?.len()),
        "The Microsoft firmware download failed ({})",
        output.status
    );
    let effective = Url::parse(std::str::from_utf8(&output.stdout)?)?;
    ensure!(
        redirect || effective.as_str() == url,
        "Unexpected firmware download location"
    );
    Ok(effective)
}

fn microsoft_cdn(url: &Url) -> bool {
    url.scheme() == "https"
        && url.host_str() == Some(CDN)
        && url.port().is_none()
        && url.username().is_empty()
        && url.password().is_none()
        && url.query().is_none()
        && url.fragment().is_none()
}

fn select_package(bytes: &[u8]) -> Result<Package> {
    let catalog: Catalog =
        serde_json::from_slice(bytes).context("Invalid Microsoft firmware catalog")?;
    ensure!(
        catalog.group == "pc_ga"
            && microsoft_cdn(&catalog.base)
            && catalog.base.path() == "/accessories/FW/",
        "Unexpected Microsoft firmware catalog"
    );
    let mut devices = catalog.devices.iter().filter(|device| {
        device.id.eq_ignore_ascii_case("045E_0B00") && device.model.eq_ignore_ascii_case("delp")
    });
    let device = devices
        .next()
        .context("Microsoft has no firmware for Elite Series 2")?;
    ensure!(
        devices.next().is_none(),
        "Microsoft returned more than one Elite Series 2 entry"
    );
    device
        .files
        .iter()
        .filter_map(|entry| parse_entry(&catalog.base, entry))
        .max_by_key(|package| (!package.beta, package.version))
        .context("Microsoft has no valid firmware package for Elite Series 2")
}

fn parse_entry(base: &Url, entry: &Entry) -> Option<Package> {
    let beta = match entry.channel.as_str() {
        "beta" => true,
        "" | "stable" | "release" => false,
        _ => return None,
    };
    let (version, hash) = entry
        .path
        .strip_prefix(PACKAGE_PREFIX)?
        .strip_suffix(".bin")?
        .split_once("_h_")?;
    let mut parts = version.split('_').map(str::parse::<u16>);
    let version = [
        parts.next()?.ok()?,
        parts.next()?.ok()?,
        parts.next()?.ok()?,
        parts.next()?.ok()?,
    ];
    if parts.next().is_some()
        || !entry
            .path
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'=' | b'.'))
    {
        return None;
    }
    let sha256 = URL_SAFE.decode(hash).ok()?.try_into().ok()?;
    let url = base.join(&entry.path).ok()?;
    Some(Package {
        url,
        sha256,
        version,
        beta,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const PACKAGE: &str =
        "DELP_045E_0B00_v_5_23_6_0_h_JxWi1z5Qk2QjWtZUAC3puP7TebjR789X3GyCFqNKjtg=.bin";

    fn catalog(base: &str, path: &str) -> serde_json::Value {
        json!({
            "g": "pc_ga", "p": base,
            "d": [{"__n": "delp", "id": "045E_0B00", "f": [{"__t": "beta", "p": path}]}],
        })
    }

    #[test]
    fn identifies_microsofts_beta_and_prefers_an_available_stable_package() {
        let base = format!("https://{CDN}/accessories/FW/");
        let mut catalog = catalog(&base, PACKAGE);
        let package = select_package(&serde_json::to_vec(&catalog).unwrap()).unwrap();
        assert!(package.beta);
        assert_eq!(package.version, [5, 23, 6, 0]);
        assert_eq!(package.url.as_str(), format!("{base}{PACKAGE}"));
        catalog["d"][0]["f"].as_array_mut().unwrap().push(json!({
            "__t": "stable", "p": PACKAGE.replace("5_23_6_0", "5_22_1_0"),
        }));
        let package = select_package(&serde_json::to_vec(&catalog).unwrap()).unwrap();
        assert!(!package.beta);
        assert_eq!(package.version, [5, 22, 1, 0]);
    }

    #[test]
    fn rejects_untrusted_origins_models_and_malformed_hash_paths() {
        let base = format!("https://{CDN}/accessories/FW/");
        let external = "https://example.com/accessories/FW/";
        for document in [
            catalog(external, PACKAGE),
            catalog(&base, &PACKAGE.replace("DELP", "MERL")),
            catalog(&base, &PACKAGE.replace("JxWi1", "../")),
            catalog(&base, &PACKAGE.replace("JxWi1", "")),
        ] {
            assert!(select_package(&serde_json::to_vec(&document).unwrap()).is_err());
        }
    }
}
