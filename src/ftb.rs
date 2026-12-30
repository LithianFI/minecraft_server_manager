use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::Deserialize;

use crate::config::FtbPack;
use crate::modpack::{PackVersionInfo, PackVersions};
use crate::pack_update::{Origin, Release, ReleaseFile};
use crate::state::{AppState, WsEvent};

/// FTB moved off api.modpacks.ch; newer packs (e.g. FTB Evolution 2) only exist here.
pub const FTB_API_BASE: &str = "https://api.feed-the-beast.com/v1/modpacks/public";

// ── FTB API types ──────────────────────────────────────────────────────────────

#[derive(Deserialize)]
struct FtbVersionDetails {
    #[serde(default)]
    name: String,
    targets: Vec<FtbTarget>,
    files: Vec<FtbFile>,
}

#[derive(Deserialize)]
struct FtbTarget {
    name: String,
    version: String,
    #[serde(rename = "type")]
    kind: String,
}

#[derive(Deserialize)]
struct FtbFile {
    #[serde(default)]
    id: u64,
    name: String,
    path: String,
    url: String,
    #[serde(default)]
    clientonly: bool,
    #[serde(default)]
    size: Option<u64>,
    #[serde(default)]
    hashes: FtbHashes,
}

#[derive(Deserialize, Default)]
struct FtbHashes {
    #[serde(default)]
    sha512: Option<String>,
}

#[derive(Deserialize)]
struct FtbPackDetails {
    name: String,
    versions: Vec<FtbPackVersion>,
}

#[derive(Deserialize)]
struct FtbPackVersion {
    id: u64,
    name: String,
    #[serde(default)]
    updated: i64,
    #[serde(default)]
    private: bool,
    /// "release", "beta", "alpha" or "archived"
    #[serde(default, rename = "type")]
    channel: String,
    #[serde(default)]
    targets: Vec<FtbTarget>,
}

// ── Public entry point ─────────────────────────────────────────────────────────

pub struct FtbImportRequest {
    pub pack_id: u64,
    pub version_id: u64,
    pub server_path: String,
    pub instance_name: String,
    pub port: u16,
}

pub async fn import_ftb(state: Arc<AppState>, req: FtbImportRequest) {
    let server_path_str = req.server_path.clone();
    match do_import(&state, req).await {
        Ok(()) => {
            let _ = state.log_tx.send(WsEvent::ModpackLog { message: "Done!".to_string() });
            let _ = state.log_tx.send(WsEvent::ModpackDone { server_path: server_path_str });
        }
        Err(e) => {
            let _ = state.log_tx.send(WsEvent::ModpackFailed { error: e });
        }
    }
}

async fn do_import(state: &Arc<AppState>, req: FtbImportRequest) -> Result<(), String> {
    let log = |msg: &str| {
        let _ = state.log_tx.send(WsEvent::ModpackLog { message: msg.to_string() });
    };

    log("Fetching modpack info from FTB…");

    let version = fetch_version(&state.http_client, req.pack_id, &req.version_id.to_string()).await?;
    let (mc_version, loader_name, loader_version) = read_targets(&version.targets)?;

    log(&format!(
        "MC {} | {}{}",
        mc_version,
        loader_name.as_deref().unwrap_or("vanilla"),
        loader_version.as_deref().map(|v| format!(" {v}")).unwrap_or_default(),
    ));

    // Instance ID + collision check
    let instance_id = crate::instance_admin::slugify(&req.instance_name);
    if instance_id.is_empty() {
        return Err("Instance name produces an empty ID".to_string());
    }
    if state.instances.read().await.contains_key(&instance_id) {
        return Err(format!("An instance named '{}' already exists", instance_id));
    }

    // Resolve server directory
    let server_path: PathBuf = if req.server_path.trim().is_empty() {
        crate::config::data_dir().join("servers").join(&instance_id)
    } else {
        PathBuf::from(&req.server_path)
    };

    log(&format!("Creating directory {}…", server_path.display()));
    tokio::fs::create_dir_all(&server_path).await
        .map_err(|e| format!("Failed to create directory: {}", e))?;

    // Install loader
    let make_log: Arc<dyn Fn(String) -> WsEvent + Send + Sync + 'static> =
        Arc::new(|msg| WsEvent::ModpackLog { message: msg });

    match loader_name.as_deref() {
        Some("neoforge") => {
            let ver = loader_version.as_deref().unwrap_or("").to_string();
            log(&format!("Installing NeoForge {}…", ver));
            crate::setup::download_and_run_installer(state, &ver, &server_path, make_log).await?;
        }
        Some("forge") => {
            let ver = loader_version.as_deref().unwrap_or("").to_string();
            log(&format!("Installing Forge {}…", ver));
            crate::modpack::install_forge(state, &mc_version, &ver, &server_path, make_log).await?;
        }
        Some("fabric") => {
            let ver = loader_version.as_deref().unwrap_or("").to_string();
            log(&format!("Installing Fabric {}…", ver));
            crate::modpack::install_fabric(state, &mc_version, &ver, &server_path, make_log).await?;
        }
        _ => {
            log("No known mod loader — skipping loader installation.");
        }
    }

    // Download files (skip client-only)
    let server_files: Vec<&FtbFile> = version.files.iter()
        .filter(|f| !f.clientonly)
        .collect();

    log(&format!("Downloading {} files…", server_files.len()));

    for (i, file) in server_files.iter().enumerate() {
        // Resolve destination: path field is like "mods", "config", etc.
        let dest = file_destination(&server_path, &file.path, &file.name)?;

        if let Some(parent) = dest.parent() {
            tokio::fs::create_dir_all(parent).await
                .map_err(|e| format!("Failed to create dir for {}: {}", file.name, e))?;
        }

        let effective_url = file_url(file, req.pack_id, &req.version_id.to_string());

        let bytes = state.http_client
            .get(&effective_url)
            .header("User-Agent", "msm/0.1")
            .send().await
            .and_then(|r| r.error_for_status())
            .map_err(|e| format!("Failed to download {}: {}", file.name, e))?
            .bytes().await
            .map_err(|e| format!("Failed to read {}: {}", file.name, e))?;

        tokio::fs::write(&dest, &bytes[..]).await
            .map_err(|e| format!("Failed to write {}: {}", file.name, e))?;

        log(&format!("[{}/{}] {}/{}", i + 1, server_files.len(), file.path, file.name));
    }

    // Java version detection
    let java_path = crate::java::pick_for_minecraft(&mc_version, log).await;

    // Register instance
    log("Registering instance…");

    let config = crate::config::InstanceConfig::new(
        crate::config::InstanceMeta {
            name: instance_id.clone(),
            display_name: Some(req.instance_name),
            minecraft_version: mc_version,
            loader: loader_name,
            loader_version,
            port: req.port,
            modrinth_project_id: None,
            modrinth_version_id: None,
            ftb_pack: Some(crate::config::FtbPack { pack_id: req.pack_id, version_id: req.version_id }),
        },
        crate::config::ServerConfig {
            path: server_path,
            java_opts: None,
            java_path,
        },
    );

    let info = crate::instance_admin::register(state, instance_id, config).await?;
    let _ = state.log_tx.send(WsEvent::InstanceAdded { instance: info });

    Ok(())
}

async fn get_json<T: serde::de::DeserializeOwned>(client: &reqwest::Client, url: String) -> Result<T, String> {
    client
        .get(url)
        .header("User-Agent", "msm/0.1")
        .send().await
        .and_then(|r| r.error_for_status())
        .map_err(|e| format!("FTB API error: {}", e))?
        .json().await
        .map_err(|e| format!("Failed to parse FTB's answer: {}", e))
}

async fn fetch_version(client: &reqwest::Client, pack_id: u64, version_id: &str) -> Result<FtbVersionDetails, String> {
    get_json(client, format!("{}/modpack/{}/{}", FTB_API_BASE, pack_id, version_id)).await
}

/// (Minecraft version, loader, loader version)
fn read_targets(targets: &[FtbTarget]) -> Result<(String, Option<String>, Option<String>), String> {
    let minecraft = targets.iter()
        .find(|t| t.kind == "game" && t.name == "minecraft")
        .map(|t| t.version.clone())
        .ok_or("No Minecraft version in FTB manifest")?;
    let loader = targets.iter().find(|t| t.kind == "modloader");
    Ok((minecraft, loader.map(|t| t.name.clone()), loader.map(|t| t.version.clone())))
}

/// FTB's file API is used when the manifest has no address.
fn file_url(file: &FtbFile, pack_id: u64, version_id: &str) -> String {
    if file.url.starts_with("http") {
        file.url.clone()
    } else {
        format!("{}/modpack/{}/{}/file/{}", FTB_API_BASE, pack_id, version_id, file.id)
    }
}

pub async fn list_pack_versions(client: &reqwest::Client, pack: &FtbPack) -> Result<PackVersions, String> {
    let details: FtbPackDetails = get_json(client, format!("{}/modpack/{}", FTB_API_BASE, pack.pack_id)).await?;
    let mut versions: Vec<FtbPackVersion> = details.versions.into_iter().filter(|v| !v.private || v.id == pack.version_id).collect();
    versions.sort_by_key(|v| std::cmp::Reverse((v.updated, v.id)));
    Ok(PackVersions {
        title: details.name,
        installed_version_id: Some(pack.version_id.to_string()),
        versions: versions.into_iter().map(|v| {
            let of_kind = |kind: &str, name: fn(&FtbTarget) -> &String| v.targets.iter().filter(|t| t.kind == kind).map(|t| name(t).clone()).collect();
            PackVersionInfo {
                id: v.id.to_string(),
                version_number: v.name.clone(),
                game_versions: of_kind("game", |t| &t.version),
                loaders: of_kind("modloader", |t| &t.name),
                channel: v.channel,
                date_published: chrono::DateTime::from_timestamp(v.updated, 0).map(|d| d.to_rfc3339()).unwrap_or_default(),
                name: v.name,
            }
        }).collect(),
    })
}

pub async fn load_release(client: &reqwest::Client, pack_id: u64, version_id: &str) -> Result<Release, String> {
    // It goes into an address
    version_id.parse::<u64>().map_err(|_| format!("'{}' isn't an FTB version", version_id))?;
    let version = fetch_version(client, pack_id, version_id).await?;
    let (minecraft, loader, loader_version) = read_targets(&version.targets)?;
    let mut files = std::collections::BTreeMap::new();
    for file in version.files.iter().filter(|f| !f.clientonly) {
        files.insert(relative_path(&file.path, &file.name)?, ReleaseFile {
            sha512: file.hashes.sha512.clone().filter(|h| !h.is_empty()),
            project_id: None,
            origin: if file.size == Some(0) { Origin::Empty } else { Origin::Url(file_url(file, pack_id, version_id)) },
        });
    }
    Ok(Release { pack_name: "FTB modpack".to_string(), version_name: version.name, minecraft, loader, loader_version, files, archive: None })
}

/// Where a manifest file goes: `dir` is like "./config/" or "mods". Refuses `..`, so a bad
/// manifest can't write outside the server directory.
fn file_destination(server_path: &Path, dir: &str, name: &str) -> Result<PathBuf, String> {
    crate::modpack::safe_pack_path(server_path, &relative_path(dir, name)?)
}

fn relative_path(dir: &str, name: &str) -> Result<String, String> {
    let parts: Vec<&str> = dir.split('/').filter(|part| !matches!(*part, "" | ".")).chain([name]).collect();
    let relative = parts.join("/");
    crate::modpack::safe_pack_path(Path::new("/"), &relative)?;
    Ok(relative)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn places_files_inside_the_server_only() {
        let root = Path::new("/srv/a");
        let dest = |dir, name| file_destination(root, dir, name);
        assert_eq!(dest("./mods/", "x.jar").unwrap(), root.join("mods/x.jar"));
        assert_eq!(dest("./", "x.txt").unwrap(), root.join("x.txt"));
        assert_eq!(dest("", "x.txt").unwrap(), root.join("x.txt"));
        assert_eq!(dest("./.hidden/sub", "x").unwrap(), root.join(".hidden/sub/x"));
        for (dir, name) in [("../../home", "x"), ("mods/../..", "x"), ("mods", "../../x"), ("mods", "..")] {
            assert!(dest(dir, name).is_err(), "{dir} {name}");
        }
    }
}
