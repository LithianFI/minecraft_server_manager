use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha512};

use crate::pack_update::{Origin, Release, ReleaseFile, StagedUpdate};
use crate::state::{AppState, WsEvent};
use crate::update::UpdateJob;

// ── Modrinth API types ─────────────────────────────────────────────────────────

#[derive(Deserialize)]
struct ModrinthVersionFile {
    url: String,
    filename: String,
    primary: bool,
}

#[derive(Deserialize)]
pub(crate) struct ModrinthVersion {
    project_id: String,
    #[serde(default)]
    version_number: String,
    files: Vec<ModrinthVersionFile>,
}

// ── mrpack manifest ────────────────────────────────────────────────────────────

#[derive(Deserialize)]
pub(crate) struct PackIndex {
    pub(crate) name: String,
    pub(crate) dependencies: HashMap<String, String>,
    pub(crate) files: Vec<PackFile>,
}

#[derive(Deserialize)]
pub(crate) struct PackFile {
    pub(crate) path: String,
    pub(crate) hashes: PackHashes,
    pub(crate) downloads: Vec<String>,
    #[serde(default)]
    pub(crate) env: Option<EnvSpec>,
    #[serde(default, rename = "fileSize")]
    pub(crate) file_size: Option<u64>,
}

#[derive(Deserialize)]
pub(crate) struct PackHashes {
    pub(crate) sha512: Option<String>,
    #[serde(default)]
    pub(crate) sha1: Option<String>,
}

#[derive(Deserialize)]
pub(crate) struct EnvSpec {
    pub(crate) server: Option<String>,
    #[serde(default)]
    pub(crate) client: Option<String>,
}

// ── Fabric meta ────────────────────────────────────────────────────────────────

#[derive(Deserialize)]
struct FabricInstallerMeta {
    version: String,
    stable: bool,
}

// ── Public entry point ─────────────────────────────────────────────────────────

pub struct ImportRequest {
    pub version_id: String,
    pub server_path: String,
    pub instance_name: String,
    pub port: u16,
}

pub async fn import_modpack(state: Arc<AppState>, req: ImportRequest) {
    let server_path = req.server_path.clone();
    match do_import(&state, req).await {
        Ok(()) => {
            let _ = state.log_tx.send(WsEvent::ModpackLog { message: "Done!".to_string() });
            let _ = state.log_tx.send(WsEvent::ModpackDone { server_path });
        }
        Err(e) => {
            let _ = state.log_tx.send(WsEvent::ModpackFailed { error: e });
        }
    }
}

async fn do_import(state: &Arc<AppState>, req: ImportRequest) -> Result<(), String> {
    let log = |msg: &str| {
        let _ = state.log_tx.send(WsEvent::ModpackLog { message: msg.to_string() });
    };

    // ── 1. Fetch version info ──────────────────────────────────────────────────
    log("Fetching modpack info from Modrinth…");

    let version: ModrinthVersion = state.http_client
        .get(format!("https://api.modrinth.com/v2/version/{}", req.version_id))
        .header("User-Agent", "msm/0.1")
        .send().await
        .and_then(|r| r.error_for_status())
        .map_err(|e| format!("Failed to fetch version: {}", e))?
        .json().await
        .map_err(|e| format!("Failed to parse version info: {}", e))?;

    let modrinth_project_id = version.project_id.clone();
    let mrpack_file = version.files.iter()
        .find(|f| f.primary)
        .ok_or_else(|| "No primary file found in this version".to_string())?;

    // ── 2. Download mrpack ─────────────────────────────────────────────────────
    let msg = format!("Downloading {}…", mrpack_file.filename);
    log(&msg);

    let mrpack_bytes = state.http_client
        .get(&mrpack_file.url)
        .header("User-Agent", "msm/0.1")
        .send().await
        .and_then(|r| r.error_for_status())
        .map_err(|e| format!("Download failed: {}", e))?
        .bytes().await
        .map_err(|e| format!("Download read error: {}", e))?;

    // ── 3. Parse manifest ──────────────────────────────────────────────────────
    log("Parsing modpack manifest…");

    let bytes_vec = mrpack_bytes.to_vec();
    let index = tokio::task::spawn_blocking({
        let b = bytes_vec.clone();
        move || parse_mrpack_index(&b)
    }).await.map_err(|_| "Manifest parse task panicked".to_string())??;

    let mc_version = index.dependencies.get("minecraft")
        .cloned()
        .ok_or_else(|| "Modpack has no minecraft version in dependencies".to_string())?;

    let (loader, loader_version) = detect_loader(&index.dependencies);

    let info_msg = format!(
        "Modpack: {} — MC {} | {}{}",
        index.name,
        mc_version,
        loader.as_deref().unwrap_or("vanilla"),
        loader_version.as_deref().map(|v| format!(" {}", v)).unwrap_or_default()
    );
    log(&info_msg);

    // ── 4. Check for ID collision ──────────────────────────────────────────────
    let instance_id = crate::instance_admin::slugify(&req.instance_name);
    if instance_id.is_empty() {
        return Err("Instance name produces an empty ID".to_string());
    }
    if state.instances.read().await.contains_key(&instance_id) {
        return Err(format!("An instance named '{}' already exists", instance_id));
    }

    // ── 5. Create server directory ─────────────────────────────────────────────
    let server_path = if req.server_path.trim().is_empty() {
        crate::config::data_dir().join("servers").join(&instance_id)
    } else {
        PathBuf::from(&req.server_path)
    };
    let msg = format!("Creating directory {}…", server_path.display());
    log(&msg);
    tokio::fs::create_dir_all(&server_path).await
        .map_err(|e| format!("Failed to create directory: {}", e))?;

    // ── 6. Extract overrides ───────────────────────────────────────────────────
    log("Extracting config overrides…");
    {
        let b = bytes_vec.clone();
        let dest = server_path.clone();
        tokio::task::spawn_blocking(move || extract_overrides(&b, &dest))
            .await
            .map_err(|_| "Override extraction panicked".to_string())??;
    }

    // ── 7. Install loader ──────────────────────────────────────────────────────
    let make_log: Arc<dyn Fn(String) -> WsEvent + Send + Sync + 'static> =
        Arc::new(|msg| WsEvent::ModpackLog { message: msg });

    match loader.as_deref() {
        Some("neoforge") => {
            let nf_ver = loader_version.as_deref().unwrap_or("").to_string();
            let msg = format!("Installing NeoForge {}…", nf_ver);
            log(&msg);
            crate::setup::download_and_run_installer(state, &nf_ver, &server_path, make_log).await?;
        }
        Some("forge") => {
            let forge_ver = loader_version.as_deref().unwrap_or("").to_string();
            let msg = format!("Installing Forge {}…", forge_ver);
            log(&msg);
            install_forge(state, &mc_version, &forge_ver, &server_path, make_log).await?;
        }
        Some("fabric") => {
            let fabric_ver = loader_version.as_deref().unwrap_or("").to_string();
            let msg = format!("Installing Fabric loader {}…", fabric_ver);
            log(&msg);
            install_fabric(state, &mc_version, &fabric_ver, &server_path, make_log).await?;
        }
        _ => {
            log("No known mod loader — skipping loader installation.");
        }
    }

    // ── 8. Download mod files ──────────────────────────────────────────────────
    let server_files = index.server_files();

    let msg = format!("Downloading {} mod files…", server_files.len());
    log(&msg);
    let _ = tokio::fs::create_dir_all(server_path.join("mods")).await;
    download_pack_files(state, &server_path, &server_files, log).await?;

    // ── 9. Detect Java version ─────────────────────────────────────────────────
    let java_path = crate::java::pick_for_minecraft(&mc_version, log).await;

    // ── 10. Register instance ──────────────────────────────────────────────────
    log("Registering instance…");

    let config = crate::config::InstanceConfig::new(
        crate::config::InstanceMeta {
            name: instance_id.clone(),
            display_name: Some(req.instance_name),
            minecraft_version: mc_version,
            loader,
            loader_version,
            port: req.port,
            modrinth_project_id: Some(modrinth_project_id),
            modrinth_version_id: Some(req.version_id.clone()),
            ftb_pack: None,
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

// ── Modpack updates ────────────────────────────────────────────────────────────

#[derive(Deserialize, Serialize)]
pub struct PackVersionInfo {
    pub id: String,
    pub name: String,
    pub version_number: String,
    #[serde(default)]
    pub game_versions: Vec<String>,
    #[serde(default)]
    pub loaders: Vec<String>,
    /// "release", "beta", "alpha" or (FTB) "archived"; empty when unknown
    #[serde(default, alias = "version_type")]
    pub channel: String,
    pub date_published: String,
}

impl PackVersionInfo {
    pub fn is_test_version(&self) -> bool {
        matches!(self.channel.to_ascii_lowercase().as_str(), "alpha" | "beta")
    }

    /// Withdrawn by its author
    pub fn is_archived(&self) -> bool {
        self.channel.eq_ignore_ascii_case("archived")
    }
}

#[derive(Serialize)]
pub struct PackVersions {
    pub title: String,
    pub installed_version_id: Option<String>,
    /// Newest first
    pub versions: Vec<PackVersionInfo>,
}

pub async fn list_pack_versions(
    client: &reqwest::Client,
    project_id: &str,
    installed_version_id: Option<String>,
) -> Result<PackVersions, String> {
    #[derive(Deserialize)]
    struct Project { title: String }

    let get = |url: String| client.get(url).header("User-Agent", "msm/0.1").send();
    let project: Project = get(format!("https://api.modrinth.com/v2/project/{}", project_id)).await
        .and_then(|r| r.error_for_status())
        .map_err(|e| format!("Failed to fetch modpack: {}", e))?
        .json().await
        .map_err(|e| format!("Failed to parse modpack: {}", e))?;
    let versions: Vec<PackVersionInfo> = get(format!("https://api.modrinth.com/v2/project/{}/version", project_id)).await
        .and_then(|r| r.error_for_status())
        .map_err(|e| format!("Failed to fetch modpack versions: {}", e))?
        .json().await
        .map_err(|e| format!("Failed to parse modpack versions: {}", e))?;

    Ok(PackVersions { title: project.title, installed_version_id, versions })
}

/// The modpack a server was made from.
#[derive(Debug, Clone, PartialEq)]
pub enum PackRef {
    /// The installed version is unknown for packs imported before MSM recorded it
    Modrinth { project_id: String, version_id: Option<String> },
    Ftb(crate::config::FtbPack),
}

impl PackRef {
    pub fn source(&self) -> &'static str {
        match self {
            PackRef::Modrinth { .. } => "modrinth",
            PackRef::Ftb(_) => "ftb",
        }
    }

    pub fn installed_version(&self) -> Option<String> {
        match self {
            PackRef::Modrinth { version_id, .. } => version_id.clone(),
            PackRef::Ftb(pack) => Some(pack.version_id.to_string()),
        }
    }

    pub async fn list_versions(&self, client: &reqwest::Client) -> Result<PackVersions, String> {
        match self {
            PackRef::Modrinth { project_id, version_id } => list_pack_versions(client, project_id, version_id.clone()).await,
            PackRef::Ftb(pack) => crate::ftb::list_pack_versions(client, pack).await,
        }
    }

    pub async fn load_release(&self, state: &AppState, instance_dir: &Path, version_id: &str) -> Result<Release, String> {
        match self {
            PackRef::Modrinth { project_id, .. } => load_mrpack_release(state, instance_dir, project_id, version_id).await,
            PackRef::Ftb(pack) => crate::ftb::load_release(&state.http_client, pack.pack_id, version_id).await,
        }
    }
}

async fn fetch_version(client: &reqwest::Client, version_id: &str) -> Result<ModrinthVersion, String> {
    client
        .get(format!("https://api.modrinth.com/v2/version/{}", version_id))
        .header("User-Agent", "msm/0.1")
        .send().await
        .and_then(|r| r.error_for_status())
        .map_err(|e| format!("Failed to fetch version {}: {}", version_id, e))?
        .json().await
        .map_err(|e| format!("Failed to parse version {}: {}", version_id, e))
}

const PACK_CACHE_DIR: &str = "pack-cache";

/// A modpack version's .mrpack, downloaded once and kept in the instance folder.
pub(crate) async fn cached_mrpack(state: &AppState, instance_dir: &Path, version_id: &str) -> Result<PathBuf, String> {
    check_file_name(version_id)?;
    let path = instance_dir.join(PACK_CACHE_DIR).join(format!("{}.mrpack", version_id));
    if path.exists() {
        return Ok(path);
    }
    let version = fetch_version(&state.http_client, version_id).await?;
    let file = version.files.iter()
        .find(|f| f.primary)
        .ok_or_else(|| format!("Version {} has no primary file", version_id))?;
    let bytes = state.http_client
        .get(&file.url)
        .header("User-Agent", "msm/0.1")
        .send().await
        .and_then(|r| r.error_for_status())
        .map_err(|e| format!("Download failed: {}", e))?
        .bytes().await
        .map_err(|e| format!("Download read error: {}", e))?;
    std::fs::create_dir_all(path.parent().unwrap()).map_err(|e| e.to_string())?;
    // Renamed into place, so an interrupted write isn't mistaken for the pack
    let partial = path.with_extension(format!("{}.partial", chrono::Utc::now().timestamp_micros()));
    std::fs::write(&partial, bytes)
        .and_then(|_| std::fs::rename(&partial, &path))
        .map_err(|e| format!("Failed to cache modpack: {}", e))?;
    Ok(path)
}

/// Only the installed version's .mrpack is needed after an update.
fn prune_pack_cache(instance_dir: &Path, installed: &str) {
    let keep = format!("{}.mrpack", installed);
    let Ok(entries) = std::fs::read_dir(instance_dir.join(PACK_CACHE_DIR)) else { return };
    for entry in entries.flatten().filter(|e| e.file_name() != keep.as_str()) {
        if let Err(e) = std::fs::remove_file(entry.path()) {
            tracing::warn!("Failed to remove {}: {}", entry.path().display(), e);
        }
    }
}

async fn load_mrpack_release(state: &AppState, instance_dir: &Path, project_id: &str, version_id: &str) -> Result<Release, String> {
    let version = fetch_version(&state.http_client, version_id).await?;
    if version.project_id != project_id {
        return Err("That version belongs to a different modpack.".to_string());
    }
    let path = cached_mrpack(state, instance_dir, version_id).await?;
    tokio::task::spawn_blocking(move || read_mrpack_release(path, version.version_number))
        .await
        .map_err(|e| format!("Reading the modpack failed: {}", e))?
}

fn read_mrpack_release(path: PathBuf, version_name: String) -> Result<Release, String> {
    let bytes = std::fs::read(&path).map_err(|e| format!("Failed to read {}: {}", path.display(), e))?;
    let index = parse_mrpack_index(&bytes)?;
    let minecraft = index.dependencies.get("minecraft").cloned().ok_or("Modpack has no minecraft version in dependencies")?;
    let (loader, loader_version) = detect_loader(&index.dependencies);

    let mut files = std::collections::BTreeMap::new();
    for file in index.server_files() {
        safe_pack_path(Path::new("/"), &file.path)?;
        let Some(url) = file.downloads.first() else { continue };
        files.insert(file.path.clone(), ReleaseFile {
            sha512: file.hashes.sha512.clone(),
            project_id: crate::distribution::project_from_url(url).filter(|_| url.contains("modrinth.com/")),
            origin: Origin::Url(url.clone()),
        });
    }
    // Overrides win over the index, and server-overrides over overrides
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(&bytes)).map_err(|e| format!("Failed to open mrpack archive: {}", e))?;
    for prefix in ["overrides/", "server-overrides/"] {
        for i in 0..archive.len() {
            let mut entry = archive.by_index(i).map_err(|e| format!("ZIP read error: {}", e))?;
            let name = entry.name().map_err(|e| format!("ZIP read error: {}", e))?.into_owned();
            let Some(relative) = name.strip_prefix(prefix).filter(|r| !r.is_empty() && !entry.is_dir()) else { continue };
            safe_pack_path(Path::new("/"), relative)?;
            let mut hasher = Sha512::new();
            std::io::copy(&mut entry, &mut hasher).map_err(|e| format!("ZIP read error: {}", e))?;
            files.insert(relative.to_string(), ReleaseFile {
                sha512: Some(hex::encode(hasher.finalize())),
                project_id: None,
                origin: Origin::Archive(name.clone()),
            });
        }
    }
    Ok(Release { pack_name: index.name, version_name, minecraft, loader, loader_version, files, archive: Some(path) })
}

/// A modpack update with every changed file downloaded.
pub struct ModpackUpdate {
    version_id: String,
    staged: Arc<StagedUpdate>,
}

pub async fn prepare_modpack_update(
    state: &Arc<AppState>,
    instance_id: &str,
    version_id: String,
    installed_version_id: Option<String>,
    job: &UpdateJob,
) -> Result<ModpackUpdate, String> {
    let installed = installed_pack_version(state, instance_id, installed_version_id).await?;
    job.log("Comparing the installed and the new modpack version…");
    let (plan, old, new) = crate::pack_update::compare(state, instance_id, &installed, &version_id).await?;
    let staging = crate::config::data_dir().join("cache").join(format!("update-{}", instance_id));
    let staged = crate::pack_update::stage(state, &plan, old, new, staging, job).await?;
    Ok(ModpackUpdate { version_id, staged: Arc::new(staged) })
}

/// The recorded version, or else the one the user says is installed.
pub async fn installed_pack_version(state: &AppState, instance_id: &str, stated: Option<String>) -> Result<String, String> {
    let instances = state.instances.read().await;
    let inst = instances.get(instance_id).ok_or_else(|| format!("Instance '{}' not found", instance_id))?;
    let pack = inst.config.instance.pack().ok_or("MSM doesn't know which modpack this server uses")?;
    pack.installed_version().or(stated).ok_or_else(|| "Choose the modpack version that is currently installed".to_string())
}

impl ModpackUpdate {
    pub fn backup_label(&self) -> String {
        let (old, new) = (&self.staged.old, &self.staged.new);
        format!("Before updating {} from {} to {}", new.pack_name, old.version_name, new.version_name)
    }

    pub async fn install(&self, state: &Arc<AppState>, instance_id: &str, job: &Arc<UpdateJob>) -> Result<(), String> {
        let (server_path, instance_dir) = crate::instance::paths(state, instance_id).await?;
        let new = &self.staged.new;
        job.log(format!("Installing {} {}…", new.pack_name, new.version_name));
        let lock = crate::mod_mgr::read_lock(&instance_dir);
        let (staged, server) = (self.staged.clone(), server_path.clone());
        let plan = tokio::task::spawn_blocking(move || staged.apply(&lock, &server))
            .await
            .map_err(|e| format!("Installing the modpack's files failed: {}", e))??;
        crate::pack_update::log_plan(&plan, job);

        let (old_minecraft, old_loader, old_loader_version) = {
            let instances = state.instances.read().await;
            let meta = &instances.get(instance_id).ok_or("The server was removed")?.config.instance;
            (meta.minecraft_version.clone(), meta.loader.clone(), meta.loader_version.clone())
        };
        let is_loader_changed = new.loader != old_loader || new.loader_version != old_loader_version || new.minecraft != old_minecraft;
        if let (true, Some(loader), Some(version)) = (is_loader_changed, &new.loader, &new.loader_version) {
            job.log(format!("Installing {} {}…", crate::setup::loader_name(loader), version));
            crate::setup::run_loader_installer(state, loader, &new.minecraft, version, &server_path, job.installer_log()).await?;
        }
        let new_java = crate::setup::java_for_change(&old_minecraft, &new.minecraft, job).await;

        {
            let mut instances = state.instances.write().await;
            let inst = instances.get_mut(instance_id).ok_or("The server was removed")?;
            let meta = &mut inst.config.instance;
            meta.minecraft_version = new.minecraft.clone();
            meta.loader = new.loader.clone();
            meta.loader_version = new.loader_version.clone();
            meta.set_pack_version(&self.version_id);
            if let Some(java_path) = new_java {
                inst.config.server.java_path = java_path;
            }
            inst.config.save(&instance_dir)?;
        }
        prune_pack_cache(&instance_dir, &self.version_id);

        if let Err(e) = crate::mod_mgr::scan_mods(&state.http_client, &server_path, &instance_dir).await {
            job.log(format!("⚠ The mod list couldn't be refreshed (the update itself is fine): {}", e));
        }
        Ok(())
    }
}

// ── Loader installers ──────────────────────────────────────────────────────────

pub(crate) async fn install_forge(
    state: &Arc<AppState>,
    mc_version: &str,
    forge_version: &str,
    work_dir: &Path,
    make_log: Arc<dyn Fn(String) -> WsEvent + Send + Sync + 'static>,
) -> Result<(), String> {
    let url = format!(
        "https://maven.minecraftforge.net/net/minecraftforge/forge/{mc}-{forge}/forge-{mc}-{forge}-installer.jar",
        mc = mc_version,
        forge = forge_version,
    );

    let _ = state.log_tx.send(make_log("Downloading Forge installer…".to_string()));

    let bytes = state.http_client
        .get(&url)
        .header("User-Agent", "msm/0.1")
        .send().await
        .map_err(|e| format!("Forge download failed: {}", e))?;

    if !bytes.status().is_success() {
        return Err(format!("Forge download failed: HTTP {}", bytes.status()));
    }

    let bytes = bytes.bytes().await.map_err(|e| format!("Read error: {}", e))?;
    let installer_path = work_dir.join(format!("forge-{}-{}-installer.jar", mc_version, forge_version));
    tokio::fs::write(&installer_path, &bytes[..]).await
        .map_err(|e| format!("Failed to write Forge installer: {}", e))?;

    let _ = state.log_tx.send(make_log("Running Forge installer — this may take a few minutes…".to_string()));

    let log_tx = state.log_tx.clone();
    let inst_path = installer_path.clone();
    let work_clone = work_dir.to_path_buf();
    let make_log_clone = make_log.clone();

    let result = tokio::task::spawn_blocking(move || {
        crate::setup::run_installer_blocking(&inst_path, &work_clone, &log_tx, make_log_clone)
    }).await;

    let _ = tokio::fs::remove_file(&installer_path).await;

    match result {
        Ok(r) => r,
        Err(_) => Err("Forge installer task panicked".to_string()),
    }
}

pub(crate) async fn install_fabric(
    state: &Arc<AppState>,
    mc_version: &str,
    loader_version: &str,
    work_dir: &Path,
    make_log: Arc<dyn Fn(String) -> WsEvent + Send + Sync + 'static>,
) -> Result<(), String> {
    let _ = state.log_tx.send(make_log("Fetching Fabric installer version…".to_string()));

    let metas: Vec<FabricInstallerMeta> = state.http_client
        .get("https://meta.fabricmc.net/v2/versions/installer")
        .header("User-Agent", "msm/0.1")
        .send().await
        .map_err(|e| format!("Failed to fetch Fabric installer list: {}", e))?
        .json().await
        .map_err(|e| format!("Failed to parse Fabric installer list: {}", e))?;

    let installer_version = metas.iter()
        .find(|m| m.stable)
        .or_else(|| metas.first())
        .map(|m| m.version.clone())
        .ok_or_else(|| "No Fabric installer versions found".to_string())?;

    let url = format!(
        "https://maven.fabricmc.net/net/fabricmc/fabric-installer/{v}/fabric-installer-{v}.jar",
        v = installer_version
    );

    let msg = format!("Downloading Fabric installer {}…", installer_version);
    let _ = state.log_tx.send(make_log(msg));

    let bytes = state.http_client
        .get(&url)
        .header("User-Agent", "msm/0.1")
        .send().await
        .map_err(|e| format!("Fabric download failed: {}", e))?;

    if !bytes.status().is_success() {
        return Err(format!("Fabric download failed: HTTP {}", bytes.status()));
    }

    let bytes = bytes.bytes().await.map_err(|e| format!("Read error: {}", e))?;
    let installer_path = work_dir.join(format!("fabric-installer-{}.jar", installer_version));
    tokio::fs::write(&installer_path, &bytes[..]).await
        .map_err(|e| format!("Failed to write Fabric installer: {}", e))?;

    let _ = state.log_tx.send(make_log("Running Fabric installer…".to_string()));

    let log_tx = state.log_tx.clone();
    let inst_path = installer_path.clone();
    let work_clone = work_dir.to_path_buf();
    let mc = mc_version.to_string();
    let loader = loader_version.to_string();
    let make_log_clone = make_log.clone();

    let result = tokio::task::spawn_blocking(move || {
        run_fabric_blocking(&inst_path, &work_clone, &mc, &loader, &log_tx, make_log_clone)
    }).await;

    let _ = tokio::fs::remove_file(&installer_path).await;

    match result {
        Ok(r) => r?,
        Err(_) => return Err("Fabric installer task panicked".to_string()),
    }

    // Create run.sh so MSM can detect the loader
    let run_sh = work_dir.join("run.sh");
    if !run_sh.exists() {
        tokio::fs::write(&run_sh, "#!/usr/bin/env bash\nexec java -jar fabric-server-launch.jar \"$@\"\n").await
            .map_err(|e| format!("Failed to create run.sh: {}", e))?;
    }

    Ok(())
}

fn run_fabric_blocking(
    installer: &Path,
    work_dir: &Path,
    mc_version: &str,
    loader_version: &str,
    log_tx: &tokio::sync::broadcast::Sender<WsEvent>,
    make_log: Arc<dyn Fn(String) -> WsEvent + Send + Sync + 'static>,
) -> Result<(), String> {
    let mut child = std::process::Command::new("java")
        .args([
            "-jar", installer.to_str().unwrap_or("installer.jar"),
            "server",
            "-mcversion", mc_version,
            "-loader", loader_version,
            "-downloadMinecraft",
        ])
        .current_dir(work_dir)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| format!("Failed to launch java: {}. Is Java installed?", e))?;

    crate::setup::forward_output(child.stdout.take(), log_tx, &make_log);
    crate::setup::forward_output(child.stderr.take(), log_tx, &make_log);

    let status = child.wait().map_err(|e| format!("Fabric installer wait failed: {}", e))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("Fabric installer exited with code {}", status.code().unwrap_or(-1)))
    }
}

// ── mrpack helpers ─────────────────────────────────────────────────────────────

impl PackIndex {
    /// Files the server needs (everything not marked server: unsupported).
    fn server_files(&self) -> Vec<&PackFile> {
        self.files
            .iter()
            .filter(|f| f.env.as_ref().and_then(|e| e.server.as_deref()) != Some("unsupported"))
            .collect()
    }
}

/// Resolves a path from a modpack against `root`, refusing absolute paths and `..`
/// so a malicious pack can't write outside the server directory.
pub(crate) fn safe_pack_path(root: &Path, relative: &str) -> Result<PathBuf, String> {
    let rel = Path::new(relative);
    let ok = !relative.is_empty()
        && rel.components().all(|c| matches!(c, std::path::Component::Normal(_)));
    if ok { Ok(root.join(rel)) } else { Err(format!("Unsafe path in modpack: {}", relative)) }
}

/// Checks a download's file name from an API response: a plain name, never a path.
pub(crate) fn check_file_name(name: &str) -> Result<(), String> {
    let is_plain = Path::new(name).file_name().is_some_and(|n| n == name) && !name.contains(['/', '\\']);
    if is_plain { Ok(()) } else { Err(format!("Unsafe file name: {}", name)) }
}

/// Downloads pack files into `server_path`, verifying SHA-512 and skipping files that are
/// already present with the right hash.
async fn download_pack_files(
    state: &Arc<AppState>,
    server_path: &Path,
    files: &[&PackFile],
    log: impl Fn(&str),
) -> Result<(), String> {
    for (i, file) in files.iter().enumerate() {
        let progress = format!("[{}/{}]", i + 1, files.len());
        let dest = safe_pack_path(server_path, &file.path)?;

        if let Some(expected) = &file.hashes.sha512 {
            let (d, e) = (dest.clone(), expected.clone());
            let unchanged = tokio::task::spawn_blocking(move || crate::pack_update::hash_file(&d).as_ref() == Some(&e))
                .await
                .unwrap_or(false);
            if unchanged {
                log(&format!("{} {} (unchanged)", progress, file.path));
                continue;
            }
        }
        if let Some(parent) = dest.parent() {
            let _ = tokio::fs::create_dir_all(parent).await;
        }

        let Some(url) = file.downloads.first() else {
            log(&format!("{} Skipping {} (no download URL)", progress, file.path));
            continue;
        };

        let bytes = state.http_client
            .get(url)
            .header("User-Agent", "msm/0.1")
            .send().await
            .and_then(|r| r.error_for_status())
            .map_err(|e| format!("Failed to download {}: {}", file.path, e))?
            .bytes().await
            .map_err(|e| format!("Failed to read {}: {}", file.path, e))?;

        if let Some(expected) = &file.hashes.sha512 {
            let actual = hex::encode(Sha512::digest(&bytes));
            if &actual != expected {
                return Err(format!("Hash mismatch for {}", file.path));
            }
        }

        tokio::fs::write(&dest, &bytes[..]).await
            .map_err(|e| format!("Failed to write {}: {}", file.path, e))?;
        log(&format!("{} {}", progress, file.path));
    }
    Ok(())
}

pub(crate) fn parse_mrpack_index(bytes: &[u8]) -> Result<PackIndex, String> {
    let cursor = std::io::Cursor::new(bytes);
    let mut archive = zip::ZipArchive::new(cursor)
        .map_err(|e| format!("Failed to open mrpack archive: {}", e))?;

    let mut index_file = archive.by_name("modrinth.index.json")
        .map_err(|_| "modrinth.index.json not found in mrpack".to_string())?;

    let mut contents = String::new();
    index_file.read_to_string(&mut contents)
        .map_err(|e| format!("Failed to read manifest: {}", e))?;

    serde_json::from_str(&contents)
        .map_err(|e| format!("Failed to parse manifest: {}", e))
}

fn extract_overrides(bytes: &[u8], dest: &Path) -> Result<(), String> {
    let cursor = std::io::Cursor::new(bytes);
    let mut archive = zip::ZipArchive::new(cursor)
        .map_err(|e| format!("Failed to open mrpack archive: {}", e))?;

    for i in 0..archive.len() {
        let mut entry = archive.by_index(i)
            .map_err(|e| format!("ZIP read error: {}", e))?;

        let raw = entry.name().map_err(|e| format!("ZIP read error: {}", e))?.into_owned();

        let relative = if let Some(s) = raw.strip_prefix("overrides/") {
            s
        } else if let Some(s) = raw.strip_prefix("server-overrides/") {
            s
        } else {
            continue;
        };

        if relative.is_empty() { continue; }

        let out_path = safe_pack_path(dest, relative.trim_end_matches('/'))?;

        if entry.is_dir() {
            std::fs::create_dir_all(&out_path)
                .map_err(|e| format!("mkdir {:?}: {}", out_path, e))?;
        } else {
            if let Some(parent) = out_path.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| format!("mkdir {:?}: {}", parent, e))?;
            }
            let mut out = std::fs::File::create(&out_path)
                .map_err(|e| format!("create {:?}: {}", out_path, e))?;
            std::io::copy(&mut entry, &mut out)
                .map_err(|e| format!("write {:?}: {}", out_path, e))?;
        }
    }

    Ok(())
}

pub(crate) fn detect_loader(deps: &HashMap<String, String>) -> (Option<String>, Option<String>) {
    for (key, loader_name) in [
        ("neoforge", "neoforge"),
        ("forge", "forge"),
        ("fabric-loader", "fabric"),
        ("quilt-loader", "quilt"),
    ] {
        if let Some(ver) = deps.get(key) {
            return (Some(loader_name.to_string()), Some(ver.clone()));
        }
    }
    (None, None)
}

#[cfg(test)]
mod tests {
    use super::{check_file_name, extract_overrides, read_mrpack_release, safe_pack_path};
    use std::io::Write;
    use std::path::Path;

    #[test]
    fn allows_normal_pack_paths() {
        let root = Path::new("/srv/pack");
        assert_eq!(safe_pack_path(root, "mods/create.jar").unwrap(), root.join("mods/create.jar"));
        assert_eq!(safe_pack_path(root, "config/a b.toml").unwrap(), root.join("config/a b.toml"));
    }

    #[test]
    fn accepts_only_plain_file_names() {
        assert!(check_file_name("create-1.21.1-6.0.4 (fix).jar").is_ok());
        for bad in ["", ".", "..", "../x.jar", "/etc/x.jar", "a/b.jar", "x.jar/", "..\\x.jar"] {
            assert!(check_file_name(bad).is_err(), "{bad} should be refused");
        }
    }

    #[test]
    fn refuses_escaping_pack_paths() {
        let root = Path::new("/srv/pack");
        for bad in ["../evil.jar", "mods/../../evil", "/etc/passwd", "", "./mods/x.jar"] {
            assert!(safe_pack_path(root, bad).is_err(), "{bad} should be refused");
        }
    }

    fn pack(entries: &[(&str, &str)]) -> Vec<u8> {
        let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        for (name, content) in entries {
            zip.start_file(*name, zip::write::SimpleFileOptions::default()).unwrap();
            zip.write_all(content.as_bytes()).unwrap();
        }
        zip.finish().unwrap().into_inner()
    }

    #[test]
    fn extracts_server_overrides_only() {
        let dir = std::env::temp_dir().join(format!("msm-overrides-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let bytes = pack(&[
            ("modrinth.index.json", "{}"),
            ("overrides/config/a.toml", "a = 1"),
            ("overrides/config/b.toml", "both"),
            ("server-overrides/config/b.toml", "server"),
            ("client-overrides/options.txt", "client"),
        ]);
        extract_overrides(&bytes, &dir).unwrap();
        assert_eq!(std::fs::read_to_string(dir.join("config/a.toml")).unwrap(), "a = 1");
        assert_eq!(std::fs::read_to_string(dir.join("config/b.toml")).unwrap(), "server");
        assert!(!dir.join("options.txt").exists() && !dir.join("modrinth.index.json").exists());

        let index = r#"{"name":"P","dependencies":{"minecraft":"1.21.1","fabric-loader":"0.16.0"},"files":[
            {"path":"mods/a.jar","hashes":{"sha512":"aa"},"downloads":["https://cdn.modrinth.com/data/AAA/versions/1/a.jar"]},
            {"path":"mods/client.jar","hashes":{"sha512":"bb"},"downloads":["https://x/c.jar"],"env":{"server":"unsupported"}}]}"#;
        let path = dir.join("p.mrpack");
        std::fs::write(&path, pack(&[
            ("modrinth.index.json", index), ("server-overrides/config/b.toml", "server"), ("overrides/config/b.toml", "both"),
        ])).unwrap();
        let release = read_mrpack_release(path.clone(), "1".into()).unwrap();
        assert_eq!(release.files.keys().collect::<Vec<_>>(), ["config/b.toml", "mods/a.jar"]);
        assert_eq!(release.files["mods/a.jar"].project_id.as_deref(), Some("AAA"));
        assert!(release.files["config/b.toml"].origin == super::Origin::Archive("server-overrides/config/b.toml".into()));
        std::fs::write(&path, pack(&[("modrinth.index.json", index), ("overrides/../../evil", "x")])).unwrap();
        assert!(read_mrpack_release(path, "1".into()).is_err());

        assert!(extract_overrides(&pack(&[("overrides/../../evil", "x")]), &dir).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
