//! Firmware updates from GitHub releases.
//!
//! The CI attaches `fan-control.bin` to every release tagged `v<version>`.
//! The device asks the GitHub API for the latest release, and on request
//! downloads the image into the inactive OTA slot and reboots into it.
//! The bootloader rolls back if the new image never confirms itself
//! (see `confirm_if_pending`).

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use esp_idf_svc::http::client::{Configuration, EspHttpConnection, FollowRedirectsPolicy};
use esp_idf_svc::http::Method;
use esp_idf_svc::ota::{EspOta, SlotState};
use serde::Deserialize;

/// `owner/repo` of the GitHub repository. The CI build sets it from
/// GITHUB_REPOSITORY, so a fork updates from its own releases.
pub const REPO: &str = match option_env!("GITHUB_REPOSITORY") {
    Some(repo) => repo,
    None => "acul021/fan-control",
};
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
const ASSET_NAME: &str = "fan-control.bin";
const USER_AGENT: &str = concat!("fan-control/", env!("CARGO_PKG_VERSION"));
/// A new image that does not reach MQTT within this time is rolled back.
pub const CONFIRM_TIMEOUT: Duration = Duration::from_secs(10 * 60);

#[derive(Debug, Clone)]
pub struct Release {
    pub version: String,
    pub url: String,
    pub page: String,
}

#[derive(Deserialize)]
struct GhRelease {
    tag_name: String,
    html_url: String,
    assets: Vec<GhAsset>,
}

#[derive(Deserialize)]
struct GhAsset {
    name: String,
    browser_download_url: String,
}

fn connection() -> Result<EspHttpConnection, String> {
    EspHttpConnection::new(&Configuration {
        // GitHub redirects downloads to long signed URLs.
        buffer_size: Some(4096),
        buffer_size_tx: Some(2048),
        timeout: Some(Duration::from_secs(30)),
        follow_redirects_policy: FollowRedirectsPolicy::FollowAll,
        crt_bundle_attach: Some(esp_idf_svc::sys::esp_crt_bundle_attach),
        ..Default::default()
    })
    .map_err(|err| format!("HTTP client: {err}"))
}

fn get(conn: &mut EspHttpConnection, url: &str, accept: &str) -> Result<(), String> {
    conn.initiate_request(Method::Get, url, &[("User-Agent", USER_AGENT), ("Accept", accept)])
        .map_err(|err| format!("request to {url}: {err}"))?;
    conn.initiate_response().map_err(|err| format!("response from {url}: {err}"))?;
    match conn.status() {
        200 => Ok(()),
        status => Err(format!("{url} answered HTTP {status}")),
    }
}

/// Asks GitHub for the latest release.
pub fn latest_release() -> Result<Release, String> {
    let url = format!("https://api.github.com/repos/{REPO}/releases/latest");
    let mut conn = connection()?;
    get(&mut conn, &url, "application/vnd.github+json")?;

    let mut body = Vec::new();
    let mut buf = [0u8; 1024];
    loop {
        let read = conn.read(&mut buf).map_err(|err| format!("reading {url}: {err}"))?;
        if read == 0 {
            break;
        }
        if body.len() + read > 64 * 1024 {
            return Err("release JSON larger than 64 KB".to_string());
        }
        body.extend_from_slice(&buf[..read]);
    }

    let release: GhRelease =
        serde_json::from_slice(&body).map_err(|err| format!("parsing release JSON: {err}"))?;
    let asset = release
        .assets
        .iter()
        .find(|asset| asset.name == ASSET_NAME)
        .ok_or_else(|| format!("release {} has no {ASSET_NAME}", release.tag_name))?;
    Ok(Release {
        version: release.tag_name.trim_start_matches('v').to_string(),
        url: asset.browser_download_url.clone(),
        page: release.html_url,
    })
}

/// True if `candidate` is a higher `x.y.z` version than the running one.
pub fn is_newer(candidate: &str) -> bool {
    fn parse(version: &str) -> Option<(u32, u32, u32)> {
        let mut parts = version.split('.').map(|part| part.parse::<u32>().ok());
        Some((parts.next()??, parts.next()??, parts.next()??))
    }
    match (parse(candidate), parse(VERSION)) {
        (Some(new), Some(current)) => new > current,
        _ => false,
    }
}

/// Downloads the image into the inactive slot and marks it for the next
/// boot. Calls `progress` with 0-100. The caller reboots afterwards.
pub fn install(release: &Release, mut progress: impl FnMut(u8)) -> Result<(), String> {
    let mut conn = connection()?;
    get(&mut conn, &release.url, "application/octet-stream")?;
    let total = conn
        .header("Content-Length")
        .and_then(|len| len.parse::<usize>().ok())
        .filter(|len| *len > 0);

    let mut ota = EspOta::new().map_err(|err| format!("OTA: {err}"))?;
    let mut update = ota.initiate_update().map_err(|err| format!("starting OTA: {err}"))?;

    let mut written = 0usize;
    let mut last_report = Instant::now();
    let mut buf = [0u8; 4096];
    loop {
        let read = match conn.read(&mut buf) {
            Ok(read) => read,
            Err(err) => {
                let _ = update.abort();
                return Err(format!("download: {err}"));
            }
        };
        if read == 0 {
            break;
        }
        if let Err(err) = update.write(&buf[..read]) {
            let _ = update.abort();
            return Err(format!("writing flash: {err}"));
        }
        written += read;
        if let Some(total) = total {
            if last_report.elapsed() >= Duration::from_secs(1) {
                last_report = Instant::now();
                progress((written * 100 / total).min(99) as u8);
            }
        }
    }

    if total.is_some_and(|total| written != total) {
        let _ = update.abort();
        return Err(format!("download ended after {written} bytes"));
    }
    // Checks the image and selects it for the next boot.
    update.complete().map_err(|err| format!("finishing OTA: {err}"))?;
    progress(100);
    log::info!("OTA: wrote {written} bytes of {}", release.version);
    Ok(())
}

static PENDING: AtomicBool = AtomicBool::new(false);

/// Records at boot whether this image still needs confirming.
pub fn init() {
    let pending = is_pending();
    PENDING.store(pending, Ordering::SeqCst);
    if pending {
        log::warn!("OTA: running new image {VERSION}, confirming once MQTT connects");
    }
}

/// Confirms the image if it was pending. Call once the device works.
pub fn confirm_if_pending() {
    if PENDING.swap(false, Ordering::SeqCst) {
        confirm();
    }
}

/// Rolls back if the image is still unconfirmed after CONFIRM_TIMEOUT.
pub fn roll_back_if_unconfirmed(uptime: Duration) {
    if PENDING.load(Ordering::SeqCst) && uptime >= CONFIRM_TIMEOUT {
        roll_back();
    }
}

/// Running slot label and its state, for the console.
pub fn running_slot() -> String {
    match EspOta::new().and_then(|ota| ota.get_running_slot()) {
        Ok(slot) => format!("{} ({:?})", slot.label, slot.state),
        Err(err) => format!("unknown ({err})"),
    }
}

/// True if this boot runs a freshly installed image that still needs
/// confirming. Without a confirmation the bootloader rolls back on the next
/// reboot.
fn is_pending() -> bool {
    EspOta::new()
        .and_then(|ota| ota.get_running_slot())
        .map(|slot| slot.state == SlotState::Unverified)
        .unwrap_or(false)
}

/// Marks the running image as good.
fn confirm() {
    match EspOta::new().and_then(|mut ota| ota.mark_running_slot_valid()) {
        Ok(()) => log::info!("OTA: image {VERSION} confirmed"),
        Err(err) => log::error!("OTA: confirming the image failed: {err}"),
    }
}

/// Marks the running image as bad and reboots into the previous one.
fn roll_back() -> ! {
    log::error!("OTA: image {VERSION} did not reach MQTT, rolling back");
    let err = EspOta::new().map(|mut ota| ota.mark_running_slot_invalid_and_reboot());
    log::error!("OTA: rollback failed: {err:?}");
    // Rebooting without confirmation also makes the bootloader roll back.
    unsafe { esp_idf_svc::sys::esp_restart() }
}
