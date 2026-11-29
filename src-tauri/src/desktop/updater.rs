use crate::core::factory::get_runtime_config;
use crate::state::AppState;
use reqwest::{Client, Proxy};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;
use tauri::{AppHandle, Emitter};

const REPO_OWNER: &str = "yalxss";
const REPO_NAME: &str = "nullex-client";
const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");

async fn build_updater_clients(state: &Arc<AppState>, timeout_secs: u64) -> Result<Vec<Client>, String> {
    let mut clients = Vec::with_capacity(2);
    let rt = get_runtime_config(state).await.unwrap_or_default();
    let mixed_port = rt.get("mixed-port").and_then(Value::as_u64).unwrap_or(0);
    if mixed_port > 0 && mixed_port <= u16::MAX as u64 {
        if let Ok(proxy) = Proxy::all(format!("http://127.0.0.1:{mixed_port}")) {
            if let Ok(c) = Client::builder()
                .timeout(Duration::from_secs(timeout_secs))
                .proxy(proxy)
                .build()
            {
                clients.push(c);
            }
        }
    }
    let direct = Client::builder()
        .timeout(Duration::from_secs(timeout_secs))
        .build()
        .map_err(|e| e.to_string())?;
    clients.push(direct);
    Ok(clients)
}

fn sanitize_installer_name(raw: &str) -> String {
    let candidate = Path::new(raw)
        .file_name()
        .and_then(|s| s.to_str())
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.contains(".."))
        .unwrap_or("Nullex-Setup.exe");
    if candidate.to_ascii_lowercase().ends_with(".exe") {
        candidate.to_string()
    } else {
        "Nullex-Setup.exe".to_string()
    }
}

fn extract_sha256_digest(asset: &Value) -> Option<String> {
    asset
        .get("digest")
        .and_then(Value::as_str)
        .and_then(|d| d.trim().strip_prefix("sha256:"))
        .map(|h| h.trim().to_ascii_lowercase())
        .filter(|h| h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit()))
}

fn parse_semver(v: &str) -> Option<(u64, u64, u64)> {
    let s = v.trim().trim_start_matches('v').trim_start_matches('V');
    let mut parts = s.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch = parts
        .next()
        .unwrap_or("0")
        .split('-')
        .next()?
        .parse()
        .ok()?;
    Some((major, minor, patch))
}

fn is_newer_version(remote: &str, current: &str) -> bool {
    match (parse_semver(remote), parse_semver(current)) {
        (Some(r), Some(c)) => r > c,
        _ => false,
    }
}

pub async fn check_update(state: &Arc<AppState>) -> Result<Option<Value>, String> {
    let clients = build_updater_clients(state, 10).await?;
    let url = format!("https://api.github.com/repos/{REPO_OWNER}/{REPO_NAME}/releases/latest");
    let mut resp = None;
    let mut last_err = None;
    for client in &clients {
        match client
            .get(&url)
            .header("User-Agent", "Nullex-Client")
            .header("Accept", "application/vnd.github.v3+json")
            .send()
            .await
        {
            Ok(r) => {
                resp = Some(r);
                break;
            }
            Err(e) => {
                last_err = Some(e);
            }
        }
    }
    let resp = resp.ok_or_else(|| {
        format!(
            "Failed to check for updates: {}",
            last_err.map(|e| e.to_string()).unwrap_or_default()
        )
    })?;

    if !resp.status().is_success() {
        return Ok(None);
    }

    let release: Value = resp
        .json()
        .await
        .map_err(|e| format!("Invalid release json: {e}"))?;

    let tag = release
        .get("tag_name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();

    if tag.is_empty() {
        return Ok(None);
    }

    if is_newer_version(tag, CURRENT_VERSION) {
        let changelog = release
            .get("body")
            .and_then(Value::as_str)
            .unwrap_or("No changelog provided.");

        Ok(Some(json!({
            "version": tag,
            "changelog": changelog
        })))
    } else {
        Ok(None)
    }
}

pub async fn download_and_install_update(
    state: &Arc<AppState>,
    app_handle: &AppHandle,
    version: &str,
) -> Result<(), String> {
    state.update_cancel.store(false, Ordering::SeqCst);

    let clients = build_updater_clients(state, 600).await?;

    let clean_ver = version.trim();
    let url = if clean_ver.is_empty() || clean_ver == "latest" {
        format!("https://api.github.com/repos/{REPO_OWNER}/{REPO_NAME}/releases/latest")
    } else {
        format!("https://api.github.com/repos/{REPO_OWNER}/{REPO_NAME}/releases/tags/{clean_ver}")
    };

    let mut release_resp = None;
    let mut last_err = None;
    let mut active_client = &clients[0];
    for client in &clients {
        match client
            .get(&url)
            .header("User-Agent", "Nullex-Client")
            .header("Accept", "application/vnd.github.v3+json")
            .send()
            .await
        {
            Ok(r) => {
                active_client = client;
                release_resp = Some(r);
                break;
            }
            Err(e) => {
                last_err = Some(e);
            }
        }
    }
    let resp = release_resp.ok_or_else(|| {
        format!(
            "Failed to query release info: {}",
            last_err.map(|e| e.to_string()).unwrap_or_default()
        )
    })?;

    if !resp.status().is_success() {
        return Err(format!("Release not found (HTTP {})", resp.status()));
    }

    let release: Value = resp.json().await.map_err(|e| e.to_string())?;
    let assets = release
        .get("assets")
        .and_then(Value::as_array)
        .ok_or_else(|| "No release assets found".to_string())?;

    let target_arch = if cfg!(target_arch = "aarch64") {
        "arm64"
    } else {
        "x64"
    };

    // Find installer exe asset matching current system architecture
    let asset = assets
        .iter()
        .find(|a| {
            let name = a.get("name").and_then(Value::as_str).unwrap_or("").to_ascii_lowercase();
            if !name.ends_with(".exe") {
                return false;
            }
            if target_arch == "arm64" {
                (name.contains("arm64") || name.contains("aarch64")) && (name.contains("setup") || name.contains("nullex"))
            } else {
                (name.contains("x64") || name.contains("x86_64")) && (name.contains("setup") || name.contains("nullex"))
            }
        })
        .or_else(|| {
            assets.iter().find(|a| {
                let name = a.get("name").and_then(Value::as_str).unwrap_or("").to_ascii_lowercase();
                if !name.ends_with(".exe") {
                    return false;
                }
                if target_arch == "arm64" {
                    name.contains("arm64") || name.contains("aarch64")
                } else {
                    !name.contains("arm64") && !name.contains("aarch64")
                }
            })
        })
        .ok_or_else(|| format!("No matching .exe installer found in release for architecture {target_arch}"))?;

    let download_url = asset
        .get("browser_download_url")
        .and_then(Value::as_str)
        .ok_or_else(|| "Missing download URL for asset".to_string())?;

    let expected_sha256 = extract_sha256_digest(asset);
    let raw_name = asset
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("Nullex-Setup.exe");
    let file_name = sanitize_installer_name(raw_name);

    let dest_path = std::env::temp_dir().join(&file_name);

    // Initial progress
    let _ = app_handle.emit(
        "ipc-update-status",
        json!([{
            "downloading": true,
            "progress": 0
        }]),
    );

    let mut download_resp = match active_client
        .get(download_url)
        .header("User-Agent", "Nullex-Client")
        .send()
        .await
    {
        Ok(r) if r.status().is_success() => r,
        Ok(r) => {
            let _ = app_handle.emit("ipc-update-status", json!([{ "downloading": false, "progress": 0 }]));
            return Err(format!("Download failed with status: {}", r.status()));
        }
        Err(e) => {
            let _ = app_handle.emit("ipc-update-status", json!([{ "downloading": false, "progress": 0 }]));
            return Err(format!("Download request failed: {e}"));
        }
    };

    let total_size = download_resp.content_length().unwrap_or(0);
    let mut downloaded: u64 = 0;
    let mut hasher = Sha256::new();

    let mut file = match tokio::fs::File::create(&dest_path).await {
        Ok(f) => f,
        Err(e) => {
            let _ = app_handle.emit("ipc-update-status", json!([{ "downloading": false, "progress": 0 }]));
            return Err(format!("Failed to create destination file: {e}"));
        }
    };

    while let Some(chunk_res) = download_resp.chunk().await.transpose() {
        if state.update_cancel.load(Ordering::SeqCst) {
            drop(file);
            let _ = tokio::fs::remove_file(&dest_path).await;
            let _ = app_handle.emit(
                "ipc-update-status",
                json!([{
                    "downloading": false,
                    "progress": 0
                }]),
            );
            return Err("Update download cancelled".to_string());
        }

        let chunk = match chunk_res {
            Ok(c) => c,
            Err(e) => {
                drop(file);
                let _ = tokio::fs::remove_file(&dest_path).await;
                let _ = app_handle.emit("ipc-update-status", json!([{ "downloading": false, "progress": 0 }]));
                return Err(format!("Error downloading chunk: {e}"));
            }
        };
        hasher.update(&chunk);
        use tokio::io::AsyncWriteExt;
        if let Err(e) = file.write_all(&chunk).await {
            drop(file);
            let _ = tokio::fs::remove_file(&dest_path).await;
            let _ = app_handle.emit("ipc-update-status", json!([{ "downloading": false, "progress": 0 }]));
            return Err(format!("Failed to write chunk: {e}"));
        }

        downloaded += chunk.len() as u64;
        let progress = if total_size > 0 {
            ((downloaded as f64 / total_size as f64) * 100.0).clamp(0.0, 100.0) as u32
        } else {
            50
        };

        let _ = app_handle.emit(
            "ipc-update-status",
            json!([{
                "downloading": true,
                "progress": progress
            }]),
        );
    }

    use tokio::io::AsyncWriteExt;
    let _ = file.flush().await;
    drop(file);

    if let Some(expected) = expected_sha256 {
        let actual = hex::encode(hasher.finalize());
        if actual != expected {
            let _ = tokio::fs::remove_file(&dest_path).await;
            let _ = app_handle.emit("ipc-update-status", json!([{ "downloading": false, "progress": 0 }]));
            return Err(format!("Installer SHA-256 verification failed (expected {expected}, got {actual})"));
        }
    }

    let _ = app_handle.emit(
        "ipc-update-status",
        json!([{
            "downloading": false,
            "progress": 100
        }]),
    );

    // Clean up core and system proxy before installer runs so files are not locked
    let _ = crate::core::manager::stop_core(state, Some(app_handle)).await;
    crate::sys::sysproxy::disable_sys_proxy_sync(false);

    // Launch installer and exit app
    #[cfg(windows)]
    {
        let res = std::process::Command::new(&dest_path).spawn();
        if let Err(e) = res {
            return Err(format!("Failed to launch installer: {e}"));
        }
        app_handle.exit(0);
    }

    Ok(())
}

pub async fn cancel_update(state: &Arc<AppState>) -> Result<(), String> {
    state.update_cancel.store(true, Ordering::SeqCst);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_version_comparison() {
        assert!(is_newer_version("1.1.1", "1.1.0"));
        assert!(is_newer_version("v1.1.1", "1.1.0"));
        assert!(is_newer_version("1.2.0", "1.1.0"));
        assert!(is_newer_version("2.0.0", "1.1.0"));
        assert!(!is_newer_version("1.1.0", "1.1.0"));
        assert!(!is_newer_version("v1.1.0", "1.1.0"));
        assert!(!is_newer_version("1.0.9", "1.1.0"));
    }
}
