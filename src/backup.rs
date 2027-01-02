use std::collections::HashMap;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use chrono::{Local, Utc};
use cron::Schedule;
use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex, OwnedMutexGuard};

use crate::config::{InstanceConfig, data_dir};
use crate::disk;
use crate::datapack_mgr::{self, DatapackLock};
use crate::mod_mgr::{self, ModLock};
use crate::scheduler::parse_cron;
use crate::state::{AppState, InstanceStatus, WsEvent};
use crate::verify::{self, Health};

#[derive(Debug, Clone, Serialize)]
pub struct BackupInfo {
    pub filename: String,
    pub size_bytes: u64,
    pub created_at: i64,
    /// e.g. "Before updating SkyBlock Plus to 1.0.9"
    pub label: Option<String>,
    /// Kept out of the normal keep-N rotation (pre-update and pre-restore backups)
    pub pinned: bool,
    /// None for backups made before MSM recorded this
    pub world_only: Option<bool>,
    pub scheduled: bool,
    /// Whether it's known to hold a working server; None if that wasn't checked
    pub health: Option<Health>,
    /// Filled in by the API
    pub is_uploaded: bool,
}

/// Stored next to each archive as `<archive>.json`.
#[derive(Debug, Default, Serialize, Deserialize)]
struct BackupMeta {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    label: Option<String>,
    #[serde(default)]
    pinned: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    world_only: Option<bool>,
    #[serde(default)]
    scheduled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    health: Option<Health>,
}

/// The instance settings that must match the server files, so a rollback puts them back too.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct SettingsSnapshot {
    pub minecraft_version: String,
    pub loader: Option<String>,
    pub loader_version: Option<String>,
    pub modrinth_version_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ftb_pack: Option<crate::config::FtbPack>,
    pub java_path: Option<String>,
}

/// Stored inside every archive as `.msm/backup.json`.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct Manifest {
    pub instance_id: String,
    world_only: bool,
    pub settings: SettingsSnapshot,
    /// All of msm.toml, for making a new server from the backup. A restore into an existing server
    /// only uses `settings`. None in older backups.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config: Option<InstanceConfig>,
    /// MSM's mod and datapack lists live outside the server folder. None in older backups, and
    /// when the folder was never scanned.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mods: Option<ModLock>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub datapacks: Option<DatapackLock>,
}

const MANIFEST_PATH: &str = ".msm/backup.json";
/// How many pinned (pre-update and pre-restore) backups to keep per instance
const KEEP_PINNED: usize = 3;

pub fn backup_dir(instance_id: &str) -> PathBuf {
    data_dir().join("backups").join(instance_id)
}

/// A name for a new backup in `dir`. Names only have whole seconds, so a taken one moves on.
fn new_backup_filename(dir: &Path) -> String {
    let mut at = Utc::now();
    loop {
        let name = format!("{}.tar.zst", at.format("%Y-%m-%d_%H-%M-%S"));
        if !dir.join(&name).exists() {
            return name;
        }
        at += chrono::Duration::seconds(1);
    }
}

pub fn parse_backup_timestamp(filename: &str) -> Option<i64> {
    let stem = filename.strip_suffix(".tar.zst")?;
    // Try with seconds first, then without
    if let Ok(dt) = chrono::NaiveDateTime::parse_from_str(stem, "%Y-%m-%d_%H-%M-%S") {
        return Some(dt.and_utc().timestamp());
    }
    if let Ok(dt) = chrono::NaiveDateTime::parse_from_str(stem, "%Y-%m-%d_%H-%M") {
        return Some(dt.and_utc().timestamp());
    }
    None
}

pub fn list_backups(instance_id: &str) -> Vec<BackupInfo> {
    let dir = backup_dir(instance_id);
    let mut infos = Vec::new();

    if let Ok(entries) = fs::read_dir(&dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("zst") {
                continue;
            }
            let filename = path.file_name().unwrap().to_string_lossy().to_string();
            let size_bytes = entry.metadata().map(|m| m.len()).unwrap_or(0);
            let created_at = parse_backup_timestamp(&filename).unwrap_or(0);
            let meta = read_meta(&path);
            infos.push(BackupInfo {
                filename,
                size_bytes,
                created_at,
                label: meta.label,
                pinned: meta.pinned,
                world_only: meta.world_only,
                scheduled: meta.scheduled,
                health: meta.health,
                is_uploaded: false,
            });
        }
    }

    infos.sort_by_key(|info| std::cmp::Reverse(info.created_at));
    infos
}

/// Backups grouped by server.
#[derive(Debug, Serialize)]
pub struct BackupGroup {
    pub instance_id: String,
    /// None when the server is no longer in MSM
    pub display_name: Option<String>,
    pub backups: Vec<BackupInfo>,
}

/// Every server's backups, including those left by deleted servers.
pub async fn list_all_backups(state: &AppState) -> Vec<BackupGroup> {
    let names: HashMap<String, String> = state.instances.read().await.values()
        .map(|i| (i.id.clone(), crate::state::InstanceInfo::from(i).display_name))
        .collect();
    let Ok(dirs) = fs::read_dir(data_dir().join("backups")) else { return Vec::new() };
    let mut groups: Vec<BackupGroup> = dirs.flatten()
        .map(|dir| {
            let instance_id = dir.file_name().to_string_lossy().into_owned();
            BackupGroup { display_name: names.get(&instance_id).cloned(), backups: list_backups(&instance_id), instance_id }
        })
        .filter(|group| !group.backups.is_empty())
        .collect();
    groups.sort_by(|a, b| (a.display_name.is_none(), &a.instance_id).cmp(&(b.display_name.is_none(), &b.instance_id)));
    groups
}

/// Makes a backup, then checks that it's a working server.
pub async fn trigger_backup(state: Arc<AppState>, instance_id: String, scheduled: bool) {
    if let Some((info, run_id)) = create_and_report(&state, &instance_id, scheduled).await {
        verify::check_backup(&state, &instance_id, &info, run_id, &verify::LIMITS).await;
    }
}

/// Like [`create_regular`], but tells the user about a failure instead of returning it.
pub async fn create_and_report(state: &AppState, instance_id: &str, scheduled: bool) -> Option<(BackupInfo, Option<u64>)> {
    match create_regular(state, instance_id, scheduled).await {
        Ok((info, run_id)) => {
            tracing::info!("Backup created: {}/{}", instance_id, info.filename);
            Some((info, run_id))
        }
        Err(e) => {
            tracing::error!("Backup failed for '{}': {}", instance_id, e);
            let _ = state.log_tx.send(WsEvent::BackupFailed { instance_id: instance_id.to_string(), error: e });
            None
        }
    }
}

/// Backs up a running or stopped server with its configured backup settings.
/// Returns the run that was backed up too, unless the server was stopped.
pub async fn create_regular(state: &AppState, instance_id: &str, scheduled: bool) -> Result<(BackupInfo, Option<u64>), String> {
    let reservation = reserve(state, instance_id).await?;
    let info = create_backup(state, instance_id, BackupKind::Regular { scheduled }, reservation.run_id).await?;
    Ok((info, reservation.run_id))
}

#[cfg(test)]
pub async fn do_create_backup(state: &AppState, instance_id: &str) -> Result<BackupInfo, String> {
    create_regular(state, instance_id, false).await.map(|(info, _)| info)
}

/// Records what a backup's check found.
pub fn set_health(state: &AppState, instance_id: &str, filename: &str, health: Health) {
    // It may have been deleted meanwhile
    let Ok(path) = backup_path(instance_id, filename) else { return };
    let meta = BackupMeta { health: Some(health), ..read_meta(&path) };
    if let Err(e) = write_meta(&path, &meta) {
        tracing::warn!("{}/{}: {}", instance_id, filename, e);
    }
    let _ = state.log_tx.send(WsEvent::BackupChecked { instance_id: instance_id.to_string() });
}

/// Checks that were cut short when MSM stopped can't be finished: the server was stopped too.
fn end_interrupted_checks(backups_root: &Path) {
    let Ok(dirs) = fs::read_dir(backups_root) else { return };
    for dir in dirs.flatten() {
        let id = dir.file_name().to_string_lossy().into_owned();
        for info in list_backups(&id).into_iter().filter(|b| b.health == Some(Health::Checking)) {
            let path = dir.path().join(&info.filename);
            let health = Some(Health::Unverified { reason: "MSM was restarted during the check".to_string() });
            if let Err(e) = write_meta(&path, &BackupMeta { health, ..read_meta(&path) }) {
                tracing::warn!("{}: {}", path.display(), e);
            }
        }
    }
}

/// A full, pinned backup taken before an update, so the update can be rolled back completely:
/// every server file plus the instance's version/loader/Java settings. Pinned backups are kept
/// out of the normal rotation (the newest few are kept). The caller holds the file lock.
pub async fn do_create_update_backup(state: &AppState, instance_id: &str, label: String) -> Result<BackupInfo, String> {
    create_pinned_backup(state, instance_id, BackupKind::Pinned { label, world_only: false, protect: None }).await
}

/// Waits until no backup of the server is being made.
pub async fn wait_for_backup(state: &AppState, instance_id: &str) {
    if let Some(lock) = backup_lock(state, instance_id).await {
        drop(lock.lock().await);
    }
}

async fn backup_lock(state: &AppState, instance_id: &str) -> Option<Arc<Mutex<()>>> {
    state.instances.read().await.get(instance_id).map(|i| i.backup_lock.clone())
}

/// Held while a regular backup is made.
struct Reservation {
    _backup: OwnedMutexGuard<()>,
    /// Keeps a stopped server from being started
    _files: Option<OwnedMutexGuard<()>>,
    /// The run being backed up; None for a stopped server
    run_id: Option<u64>,
}

async fn reserve(state: &AppState, instance_id: &str) -> Result<Reservation, String> {
    let instances = state.instances.read().await;
    let inst = instances
        .get(instance_id)
        .ok_or_else(|| format!("Instance '{}' not found", instance_id))?;
    let backup = inst
        .backup_lock
        .clone()
        .try_lock_owned()
        .map_err(|_| "A backup of this server is already running.".to_string())?;
    let (files, run_id) = match inst.status {
        InstanceStatus::Running => (None, Some(inst.run_id)),
        InstanceStatus::Stopped | InstanceStatus::Crashed => {
            let files = inst.file_lock.clone().try_lock_owned().map_err(|_| crate::instance::FILES_IN_USE.to_string())?;
            (Some(files), None)
        }
        InstanceStatus::Starting | InstanceStatus::Stopping => {
            return Err("The server is starting or stopping. Try again in a moment.".to_string());
        }
    };
    Ok(Reservation { _backup: backup, _files: files, run_id })
}

enum BackupKind {
    /// Follows the instance's backup settings
    Regular { scheduled: bool },
    Pinned {
        label: String,
        world_only: bool,
        /// A backup the rotation must leave alone, because it is about to be restored
        protect: Option<String>,
    },
}

/// The caller holds the file lock, so the server is stopped. A regular backup from before it
/// stopped may still be finishing; that one is waited for.
async fn create_pinned_backup(state: &AppState, instance_id: &str, kind: BackupKind) -> Result<BackupInfo, String> {
    let lock = backup_lock(state, instance_id)
        .await
        .ok_or_else(|| format!("Instance '{}' not found", instance_id))?;
    let _backup = lock.lock().await;
    create_backup(state, instance_id, kind, None).await
}

/// What to archive, and how many regular backups to keep.
async fn plan_backup(state: &AppState, instance_id: &str, kind: &BackupKind) -> Result<(PathBuf, Manifest, usize), String> {
    let instances = state.instances.read().await;
    let inst = instances
        .get(instance_id)
        .ok_or_else(|| format!("Instance '{}' not found", instance_id))?;
    let backup = inst.config.backup.as_ref();
    let meta = &inst.config.instance;
    let world_only = match kind {
        BackupKind::Regular { .. } => backup.is_some_and(|b| b.world_only),
        BackupKind::Pinned { world_only, .. } => *world_only,
    };
    let dir = &inst.instance_dir;
    let manifest = Manifest {
        instance_id: instance_id.to_string(),
        world_only,
        settings: SettingsSnapshot {
            minecraft_version: meta.minecraft_version.clone(),
            loader: meta.loader.clone(),
            loader_version: meta.loader_version.clone(),
            modrinth_version_id: meta.modrinth_version_id.clone(),
            ftb_pack: meta.ftb_pack.clone(),
            java_path: inst.config.server.java_path.clone(),
        },
        config: Some(inst.config.clone()),
        mods: mod_mgr::has_lock(dir).then(|| mod_mgr::read_lock(dir)),
        datapacks: datapack_mgr::has_lock(dir).then(|| datapack_mgr::read_lock(dir)),
    };
    Ok((inst.config.server.path.clone(), manifest, backup.map(|b| b.keep_count).unwrap_or(10)))
}

/// A backup of the same kind compresses about as well; without one, assume no compression.
fn estimate_size(instance_id: &str, server: &Path, world_only: bool) -> u64 {
    match list_backups(instance_id).iter().find(|b| b.world_only == Some(world_only)) {
        // Worlds grow
        Some(last) => last.size_bytes + last.size_bytes / 10,
        None if world_only => world_size(server),
        None => disk::dir_size(server),
    }
}

fn world_size(server: &Path) -> u64 {
    let level = level_name(server);
    let Ok(entries) = fs::read_dir(server) else { return 0 };
    entries
        .flatten()
        .filter(|e| is_world_dir(&e.file_name().to_string_lossy(), &level))
        .map(|e| disk::dir_size(&e.path()))
        .sum()
}

async fn ensure_room_for_backup(state: &AppState, instance_id: &str, server: &Path, world_only: bool) -> Result<(), String> {
    let (read, id, server) = (state.disk_space, instance_id.to_string(), server.to_path_buf());
    tokio::task::spawn_blocking(move || {
        disk::ensure_fits(read, "this backup", &[(&backup_dir(&id), estimate_size(&id, &server, world_only))])
    })
    .await
    .map_err(|e| format!("Checking the disk space failed: {}", e))?
}

/// An update needs room for its backup, and for undoing it: a restore unpacks the whole backup
/// before it deletes the current files.
pub async fn ensure_room_for_update(state: &AppState, instance_id: &str) -> Result<(), String> {
    let (read, id) = (state.disk_space, instance_id.to_string());
    let server = {
        let instances = state.instances.read().await;
        let inst = instances.get(instance_id).ok_or_else(|| format!("Instance '{}' not found", instance_id))?;
        inst.config.server.path.clone()
    };
    tokio::task::spawn_blocking(move || {
        let backup = (backup_dir(&id), estimate_size(&id, &server, false));
        disk::ensure_fits(read, "this update, its backup and undoing it if it fails", &[(&backup.0, backup.1), (&server, disk::dir_size(&server))])
    })
    .await
    .map_err(|e| format!("Checking the disk space failed: {}", e))?
}

/// `run_id` is the run being backed up, or None when the server is stopped.
async fn create_backup(state: &AppState, instance_id: &str, kind: BackupKind, run_id: Option<u64>) -> Result<BackupInfo, String> {
    let (server_path, manifest, keep_count) = plan_backup(state, instance_id, &kind).await?;
    let world_only = manifest.world_only;
    ensure_room_for_backup(state, instance_id, &server_path, world_only).await?;
    let manifest = serde_json::to_vec_pretty(&manifest).map_err(|e| e.to_string())?;

    let dir = backup_dir(instance_id);
    tokio::fs::create_dir_all(&dir)
        .await
        .map_err(|e| format!("Failed to create backup dir: {}", e))?;
    let filename = new_backup_filename(&dir);
    let output_path = dir.join(&filename);

    // A running server keeps writing chunks: pause saving and flush everything
    // to disk first so the archive holds a consistent world.
    if run_id.is_some() {
        pause_saving(state, instance_id).await?;
    }
    let output = output_path.clone();
    let archived = tokio::task::spawn_blocking(move || {
        write_then_rename(&output, |partial| create_tar_zst(&server_path, partial, world_only, &manifest))
    })
    .await;
    // Checked before saving resumes: a server that stopped has written its world meanwhile
    let is_consistent = match run_id {
        Some(run_id) => is_still_running(state, instance_id, run_id).await,
        None => true,
    };
    if run_id.is_some() {
        send_to_server(state, instance_id, "save-on").await;
    }

    if !is_consistent {
        let _ = fs::remove_file(&output_path);
        return Err("The server stopped during the backup, so it was discarded. Try again.".to_string());
    }
    let size_bytes = archived
        .map_err(|e| format!("Backup task panicked: {}", e))?
        .map_err(|e| format!("Failed to create archive: {}", e))?;

    let scheduled = matches!(kind, BackupKind::Regular { scheduled: true });
    let (label, protect) = match kind {
        BackupKind::Regular { .. } => (None, None),
        BackupKind::Pinned { label, protect, .. } => (Some(label), protect),
    };
    let meta = BackupMeta { pinned: label.is_some(), label, world_only: Some(world_only), scheduled, health: None };
    write_meta(&output_path, &meta)?;
    apply_retention(instance_id, keep_count, protect.as_deref());

    let _ = state.log_tx.send(WsEvent::BackupDone {
        instance_id: instance_id.to_string(),
        filename: filename.clone(),
        size_bytes,
    });
    Ok(BackupInfo {
        created_at: parse_backup_timestamp(&filename).unwrap_or_else(|| Utc::now().timestamp()),
        filename,
        size_bytes,
        label: meta.label,
        pinned: meta.pinned,
        world_only: Some(world_only),
        scheduled,
        health: None,
        is_uploaded: false,
    })
}

async fn is_still_running(state: &AppState, instance_id: &str, run_id: u64) -> bool {
    let instances = state.instances.read().await;
    instances.get(instance_id).is_some_and(|i| i.status == InstanceStatus::Running && i.run_id == run_id)
}

async fn send_to_server(state: &AppState, instance_id: &str, command: &str) -> bool {
    let processes = state.processes.lock().await;
    processes
        .get(instance_id)
        .is_some_and(|h| h.stdin_tx.send(command.to_string()).is_ok())
}

/// Sends `save-off` + `save-all flush` and waits for the server to confirm the save.
async fn pause_saving(state: &AppState, instance_id: &str) -> Result<(), String> {
    // Subscribe before sending so the confirmation line can't be missed
    let mut rx = state.log_tx.subscribe();

    if !send_to_server(state, instance_id, "save-off").await
        || !send_to_server(state, instance_id, "save-all flush").await
    {
        return Err("Server stopped before the backup could start".to_string());
    }

    let confirmed = tokio::time::timeout(std::time::Duration::from_secs(120), async {
        loop {
            match rx.recv().await {
                Ok(WsEvent::LogLine { instance_id: id, line, .. })
                    if id == instance_id && line.contains("Saved the game") => return true,
                // It is stopping or has crashed
                Ok(WsEvent::StateChanged { instance_id: id, status })
                    if id == instance_id && status != InstanceStatus::Running => return false,
                Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(_) => return false,
            }
        }
    })
    .await;

    if confirmed == Ok(false) {
        return Err("The server stopped before its world was saved. Try again.".to_string());
    }
    if confirmed.is_err() {
        send_to_server(state, instance_id, "save-on").await;
        return Err("Server did not confirm the world save (save-all flush) in time".to_string());
    }
    Ok(())
}

fn meta_path(archive: &Path) -> PathBuf {
    let mut name = archive.as_os_str().to_owned();
    name.push(".json");
    PathBuf::from(name)
}

fn read_meta(archive: &Path) -> BackupMeta {
    fs::read_to_string(meta_path(archive))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn write_meta(archive: &Path, meta: &BackupMeta) -> Result<(), String> {
    let json = serde_json::to_string_pretty(meta).map_err(|e| e.to_string())?;
    fs::write(meta_path(archive), json).map_err(|e| format!("Failed to write backup info: {}", e))
}

/// The world folder named by `level-name` in server.properties
fn level_name(server: &Path) -> String {
    crate::datapack_mgr::read_level_name(server).unwrap_or_else(|| "world".to_string())
}

/// The world folder and its separate dimension folders (`<level>_nether`, `<level>_the_end`).
/// `world*` folders always count, so backups made before `level-name` was read still restore.
fn is_world_dir(name: &str, level: &str) -> bool {
    name == level || name.starts_with(&format!("{}_", level)) || name.starts_with("world")
}

const PARTIAL_SUFFIX: &str = ".partial";

/// Runs `write` on a temporary name and renames the result to `output` when it succeeds, so an
/// incomplete archive is never listed as a backup or counted by the retention.
fn write_then_rename(output: &Path, write: impl FnOnce(&Path) -> Result<u64, String>) -> Result<u64, String> {
    let mut partial = output.as_os_str().to_owned();
    partial.push(PARTIAL_SUFFIX);
    let partial = PathBuf::from(partial);
    write(&partial)
        .and_then(|size| fs::rename(&partial, output).map(|_| size).map_err(|e| e.to_string()))
        .inspect_err(|_| {
            let _ = fs::remove_file(&partial);
        })
}

/// Removes archives left unfinished when MSM was killed during a backup.
fn remove_partial_archives(backups_root: &Path) {
    let Ok(instances) = fs::read_dir(backups_root) else { return };
    let files = instances.flatten().filter_map(|dir| fs::read_dir(dir.path()).ok()).flatten().flatten();
    for file in files.filter(|f| f.file_name().to_string_lossy().ends_with(PARTIAL_SUFFIX)) {
        if let Err(e) = fs::remove_file(file.path()) {
            tracing::warn!("Failed to remove unfinished backup {}: {}", file.path().display(), e);
        }
    }
}

fn create_tar_zst(source: &Path, output: &Path, world_only: bool, manifest: &[u8]) -> Result<u64, String> {
    let out_file =
        File::create(output).map_err(|e| format!("Failed to create backup file: {}", e))?;
    let mut encoder = zstd::Encoder::new(out_file, 3)
        .map_err(|e| format!("zstd encoder error: {}", e))?;
    // Lets the check find damage
    encoder.include_checksum(true).map_err(|e| format!("zstd encoder error: {}", e))?;
    let mut archive = tar::Builder::new(encoder);
    archive.follow_symlinks(false);

    // Written first so a restore can read it without scanning the whole archive
    let mut header = tar::Header::new_gnu();
    header.set_size(manifest.len() as u64);
    header.set_mode(0o644);
    header.set_mtime(Utc::now().timestamp() as u64);
    header.set_cksum();
    archive
        .append_data(&mut header, MANIFEST_PATH, manifest)
        .map_err(|e| format!("Failed to write backup manifest: {}", e))?;

    if world_only {
        let level = level_name(source);
        let entries =
            fs::read_dir(source).map_err(|e| format!("Cannot read server dir: {}", e))?;
        let mut found = false;
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if entry.path().is_dir() && is_world_dir(&name, &level) {
                archive
                    .append_dir_all(&name, entry.path())
                    .map_err(|e| format!("Failed to archive {}: {}", name, e))?;
                found = true;
            }
        }
        if !found {
            drop(archive);
            let _ = fs::remove_file(output);
            return Err(format!("No world folder '{}' found in the server directory", level));
        }
    } else {
        archive
            .append_dir_all(".", source)
            .map_err(|e| format!("Failed to archive server dir: {}", e))?;
    }

    let encoder =
        archive.into_inner().map_err(|e| format!("Archive finalize error: {}", e))?;
    encoder
        .finish()
        .map_err(|e| format!("zstd finish error: {}", e))?;

    let size = fs::metadata(output)
        .map_err(|e| format!("Cannot stat backup file: {}", e))?
        .len();
    Ok(size)
}

pub fn delete_backup(instance_id: &str, filename: &str) -> Result<(), String> {
    if filename.contains('/') || filename.contains('\\') || filename.contains("..") {
        return Err("Invalid backup filename".to_string());
    }
    let path = backup_dir(instance_id).join(filename);
    if !path.exists() {
        return Err("Backup not found".to_string());
    }
    fs::remove_file(&path).map_err(|e| format!("Failed to delete backup: {}", e))?;
    let _ = fs::remove_file(meta_path(&path));
    Ok(())
}

pub fn backup_path(instance_id: &str, filename: &str) -> Result<PathBuf, String> {
    let is_plain = |name: &str| !name.is_empty() && !name.contains(['/', '\\']) && !name.contains("..");
    if !is_plain(instance_id) || !is_plain(filename) {
        return Err("Invalid backup filename".to_string());
    }
    let path = backup_dir(instance_id).join(filename);
    if !path.exists() {
        return Err("Backup not found".to_string());
    }
    Ok(path)
}

pub async fn copy_backup(src_instance: &str, filename: &str, dst_instance: &str) -> Result<(), String> {
    let src = backup_path(src_instance, filename)?;
    let dst_dir = backup_dir(dst_instance);
    tokio::fs::create_dir_all(&dst_dir)
        .await
        .map_err(|e| format!("Failed to create backup dir: {}", e))?;
    let dst = dst_dir.join(filename);
    tokio::task::spawn_blocking(move || {
        write_then_rename(&dst, |partial| fs::copy(&src, partial).map_err(|e| e.to_string()))
    })
    .await
    .map_err(|e| format!("Copy task panicked: {}", e))?
    .map(|_| ())
    .map_err(|e| format!("Failed to copy backup: {}", e))
}

/// Keeps the newest `keep_count` regular backups and the newest [`KEEP_PINNED`] pinned ones;
/// the two are counted separately so routine backups never push out a pre-update backup.
/// `protect` and the newest verified backup are kept whatever their age: when a server breaks
/// without anyone noticing, that one is the way back.
fn apply_retention(instance_id: &str, keep_count: usize, protect: Option<&str>) {
    let backups = list_backups(instance_id); // newest first
    let (pinned, regular): (Vec<_>, Vec<_>) = backups.iter().partition(|b| b.pinned);
    let newest_verified = backups.iter().find(|b| b.health == Some(Health::Verified)).map(|b| b.filename.as_str());
    let dir = backup_dir(instance_id);
    let expired = regular.iter().skip(keep_count).chain(pinned.iter().skip(KEEP_PINNED));
    for backup in expired.filter(|b| ![protect, newest_verified].contains(&Some(b.filename.as_str()))) {
        let path = dir.join(&backup.filename);
        if let Err(e) = fs::remove_file(&path) {
            tracing::warn!("Failed to delete old backup {}: {}", backup.filename, e);
        }
        let _ = fs::remove_file(meta_path(&path));
    }
}

#[derive(Debug, Serialize)]
pub struct RestoreOutcome {
    /// The backup replaced the whole server directory (otherwise only the world folders)
    pub full: bool,
    /// The instance's version/loader/Java settings were put back from the backup
    pub settings_restored: bool,
    /// Why MSM's mod or datapack list may be out of date, if it couldn't be updated
    pub warnings: Vec<String>,
}

/// Restores a backup so the server matches it exactly: files added since the backup are
/// removed (for a world-only backup, only the world folders are replaced), and the instance's
/// version/loader/Java settings are put back when the backup recorded them. What gets replaced
/// is saved as a pinned backup first, so a restore can be undone.
pub async fn restore_backup(
    state: &AppState,
    instance_id: &str,
    filename: &str,
) -> Result<RestoreOutcome, String> {
    // Validate filename to prevent path traversal
    if filename.contains('/') || filename.contains('\\') || filename.contains("..") {
        return Err("Invalid backup filename".to_string());
    }

    let _files = crate::instance::lock_files(state, instance_id).await?;
    restore_locked(state, instance_id, filename, true).await
}

/// Undoes a failed update with the backup taken right before it. The caller holds the file
/// lock. The failed state isn't worth a backup of its own.
pub async fn roll_back(state: &AppState, instance_id: &str, filename: &str) -> Result<(), String> {
    restore_locked(state, instance_id, filename, false).await.map(|_| ())
}

async fn restore_locked(state: &AppState, instance_id: &str, filename: &str, save_current: bool) -> Result<RestoreOutcome, String> {
    let (server_path, instance_dir) = {
        let instances = state.instances.read().await;
        let inst = instances
            .get(instance_id)
            .ok_or_else(|| format!("Instance '{}' not found", instance_id))?;
        if !matches!(inst.status, InstanceStatus::Stopped | InstanceStatus::Crashed) {
            return Err("Instance must be stopped before restoring a backup".to_string());
        }
        (inst.config.server.path.clone(), inst.instance_dir.clone())
    };

    let backup_path = backup_dir(instance_id).join(filename);
    if !backup_path.exists() {
        return Err(format!("Backup '{}' not found", filename));
    }

    let (manifest, world_only) = tokio::task::spawn_blocking({
        let b = backup_path.clone();
        move || inspect_archive(&b)
    })
    .await
    .map_err(|e| format!("Restore task panicked: {}", e))??;

    if save_current {
        save_before_restore(state, instance_id, &server_path, filename, world_only).await?;
    }

    let server = server_path.clone();
    tokio::task::spawn_blocking(move || clean_restore(&backup_path, &server, world_only))
        .await
        .map_err(|e| format!("Restore task panicked: {}", e))?
        .map_err(|e| format!("Restore failed: {}", e))?;

    let (mods, datapacks) = match &manifest {
        Some(m) => (m.mods.clone(), m.datapacks.clone()),
        None => (None, None),
    };
    let mut warnings = Vec::new();
    if !world_only && let Err(e) = restore_mod_list(state, &server_path, &instance_dir, mods).await {
        warnings.push(format!("The mod list couldn't be updated ({}). Scan the mods folder later.", e));
    }
    if let Err(e) = restore_datapack_list(state, &server_path, &instance_dir, datapacks).await {
        warnings.push(format!("The datapack list couldn't be updated ({}). Scan the datapacks folder later.", e));
    }

    // Settings only follow a backup of this same instance (not one copied from elsewhere)
    let mut settings_restored = false;
    if let Some(m) = manifest.filter(|m| m.instance_id == instance_id) {
        let mut instances = state.instances.write().await;
        if let Some(inst) = instances.get_mut(instance_id) {
            let meta = &mut inst.config.instance;
            meta.minecraft_version = m.settings.minecraft_version;
            meta.loader = m.settings.loader;
            meta.loader_version = m.settings.loader_version;
            meta.modrinth_version_id = m.settings.modrinth_version_id;
            // Backups from before MSM recorded FTB packs don't say it isn't one
            meta.ftb_pack = m.settings.ftb_pack.or(meta.ftb_pack.take());
            inst.config.server.java_path = m.settings.java_path;
            inst.config.save(&inst.instance_dir).map_err(|e| format!("Files restored, but: {}", e))?;
            let _ = state.log_tx.send(WsEvent::InstanceUpdated {
                instance: crate::state::InstanceInfo::from(&*inst),
            });
            settings_restored = true;
        }
    }

    tracing::info!("Restored backup '{}' to instance '{}'", filename, instance_id);
    Ok(RestoreOutcome { full: !world_only, settings_restored, warnings })
}

/// Saves what a restore is about to replace. Nothing to save isn't an error: the backup may be
/// restored precisely because the world or the server folder is gone.
async fn save_before_restore(
    state: &AppState,
    instance_id: &str,
    server: &Path,
    filename: &str,
    world_only: bool,
) -> Result<(), String> {
    if !has_files_to_save(server, world_only) {
        return Ok(());
    }
    let made_at = parse_backup_timestamp(filename)
        .and_then(|t| chrono::DateTime::from_timestamp(t, 0))
        .map(|t| t.with_timezone(&Local).format("%Y-%m-%d %H:%M").to_string());
    let label = format!("Before restoring the backup from {}", made_at.as_deref().unwrap_or(filename));
    create_pinned_backup(state, instance_id, BackupKind::Pinned { label, world_only, protect: Some(filename.to_string()) })
        .await
        .map(|_| ())
        .map_err(|e| format!("Couldn't save the current state first, so nothing was restored: {}", e))
}

fn has_files_to_save(server: &Path, world_only: bool) -> bool {
    let level = level_name(server);
    let Ok(entries) = fs::read_dir(server) else { return false };
    entries
        .flatten()
        .any(|e| !world_only || (e.path().is_dir() && is_world_dir(&e.file_name().to_string_lossy(), &level)))
}

/// Puts back the mod list saved in the backup; older backups don't have one, so the restored
/// folder is scanned instead.
pub(crate) async fn restore_mod_list(state: &AppState, server: &Path, instance_dir: &Path, saved: Option<ModLock>) -> Result<(), String> {
    match saved {
        Some(lock) => mod_mgr::write_lock(instance_dir, &lock),
        None if !server.join("mods").exists() => mod_mgr::write_lock(instance_dir, &ModLock::default()),
        None => mod_mgr::scan_mods(&state.http_client, server, instance_dir).await.map(|_| ()),
    }
}

pub(crate) async fn restore_datapack_list(state: &AppState, server: &Path, instance_dir: &Path, saved: Option<DatapackLock>) -> Result<(), String> {
    match saved {
        Some(lock) => datapack_mgr::write_lock(instance_dir, &lock),
        None if !datapack_mgr::find_datapacks_dir(server).exists() => {
            datapack_mgr::write_lock(instance_dir, &DatapackLock::default())
        }
        None => datapack_mgr::scan_datapacks(&state.http_client, server, instance_dir).await.map(|_| ()),
    }
}

pub(crate) fn open_archive(path: &Path) -> Result<tar::Archive<zstd::Decoder<'static, std::io::BufReader<File>>>, String> {
    let file = File::open(path).map_err(|e| format!("Failed to open backup: {}", e))?;
    let decoder = zstd::Decoder::new(file).map_err(|e| format!("zstd decoder error: {}", e))?;
    Ok(tar::Archive::new(decoder))
}

/// First path component that isn't `.`: "./mods/x.jar" → "mods".
fn top_level(path: &Path) -> Option<String> {
    path.components()
        .find_map(|c| match c { std::path::Component::Normal(n) => Some(n.to_string_lossy().into_owned()), _ => None })
}

/// Reads the manifest, and whether the backup holds only world folders. Backups made before
/// manifests existed are classified by their contents.
pub(crate) fn inspect_archive(path: &Path) -> Result<(Option<Manifest>, bool), String> {
    let mut archive = open_archive(path)?;
    let mut all_world = true;
    for entry in archive.entries().map_err(unreadable)? {
        let mut entry = entry.map_err(unreadable)?;
        let entry_path = entry.path().map_err(|e| e.to_string())?.into_owned();
        if entry_path.ends_with(MANIFEST_PATH) {
            let mut json = String::new();
            std::io::Read::read_to_string(&mut entry, &mut json).map_err(|e| e.to_string())?;
            let manifest: Manifest = serde_json::from_str(&json).map_err(|e| format!("Invalid backup manifest: {}", e))?;
            let world_only = manifest.world_only;
            return Ok((Some(manifest), world_only));
        }
        match top_level(&entry_path) {
            Some(name) if !name.starts_with("world") => { all_world = false; break; }
            _ => {}
        }
    }
    Ok((None, all_world))
}

/// Unpacks the server files, without MSM's manifest, into an existing folder.
pub(crate) fn unpack(backup: &Path, into: &Path) -> Result<(), String> {
    let mut archive = open_archive(backup)?;
    archive.set_preserve_permissions(true);
    for entry in archive.entries().map_err(unreadable)? {
        let mut entry = entry.map_err(unreadable)?;
        let entry_path = entry.path().map_err(|e| e.to_string())?.into_owned();
        if top_level(&entry_path).as_deref() == Some(".msm") {
            continue;
        }
        // unpack_in refuses paths that would land outside the folder
        entry.unpack_in(into).map_err(|e| format!("Failed to extract {}: {}", entry_path.display(), e))?;
    }
    Ok(())
}

fn unreadable(e: std::io::Error) -> String {
    format!("Failed to read backup: {}", e)
}

const STAGING_DIR: &str = ".msm-restore-staging";
const PREVIOUS_DIR: &str = ".msm-restore-previous";

/// Unpacks into a staging folder, moves the current files aside, moves the restored ones in, and
/// only then deletes the old files. If a step fails, the moves are undone.
fn clean_restore(backup: &Path, server: &Path, world_only: bool) -> Result<(), String> {
    fs::create_dir_all(server).map_err(|e| format!("Can't create {}: {}", server.display(), e))?;
    let staging = server.join(STAGING_DIR);
    let previous = server.join(PREVIOUS_DIR);
    for leftover in [&staging, &previous] {
        if leftover.exists() {
            fs::remove_dir_all(leftover).map_err(|e| format!("Can't clear {}: {}", leftover.display(), e))?;
        }
    }
    fs::create_dir_all(&staging).map_err(|e| e.to_string())?;

    if let Err(e) = unpack(backup, &staging) {
        let _ = fs::remove_dir_all(&staging);
        return Err(e);
    }

    let level = level_name(server);
    let replaced = |name: &str| name != STAGING_DIR && name != PREVIOUS_DIR && (!world_only || is_world_dir(name, &level));
    let names_in = |dir: &Path| -> Result<Vec<String>, String> {
        Ok(fs::read_dir(dir).map_err(|e| e.to_string())?
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect())
    };

    fs::create_dir_all(&previous).map_err(|e| e.to_string())?;
    let mut moved_out = Vec::new();
    let mut moved_in = Vec::new();
    let swap = (|| -> Result<(), String> {
        for name in names_in(server)?.into_iter().filter(|n| replaced(n)) {
            fs::rename(server.join(&name), previous.join(&name)).map_err(|e| format!("Can't move {} aside: {}", name, e))?;
            moved_out.push(name);
        }
        for name in names_in(&staging)? {
            fs::rename(staging.join(&name), server.join(&name)).map_err(|e| format!("Can't move {} into place: {}", name, e))?;
            moved_in.push(name);
        }
        Ok(())
    })();

    if let Err(e) = swap {
        // Put everything back the way it was
        for name in &moved_in {
            let _ = fs::rename(server.join(name), staging.join(name));
        }
        for name in &moved_out {
            let _ = fs::rename(previous.join(name), server.join(name));
        }
        let _ = fs::remove_dir_all(&staging);
        let _ = fs::remove_dir(&previous);
        return Err(e);
    }

    let _ = fs::remove_dir_all(&previous);
    let _ = fs::remove_dir_all(&staging);
    Ok(())
}

pub fn start_schedulers(state: Arc<AppState>) {
    // Before the scheduler starts, so no backup can be in progress
    remove_partial_archives(&data_dir().join("backups"));
    end_interrupted_checks(&data_dir().join("backups"));
    tokio::spawn(run_backup_scheduler(state));
}

/// Re-reads every instance's backup settings on each tick, so enabling, disabling or
/// rescheduling backups (or adding an instance) takes effect without restarting MSM.
async fn run_backup_scheduler(state: Arc<AppState>) {
    // Parsed schedules, so an invalid one is only warned about once
    let mut parsed: HashMap<String, Option<Schedule>> = HashMap::new();
    // Schedules are in the computer's local time
    let mut last_check = Local::now();

    loop {
        tokio::time::sleep(Duration::from_secs(30)).await;
        let now = Local::now();

        let configured: Vec<(String, String, bool)> = {
            let instances = state.instances.read().await;
            instances
                .values()
                .filter_map(|inst| {
                    let backup = inst.config.backup.as_ref()?;
                    if !backup.enabled {
                        return None;
                    }
                    let schedule = backup.effective_schedule().to_string();
                    Some((inst.id.clone(), schedule, matches!(inst.status, InstanceStatus::Running)))
                })
                .collect()
        };

        for (instance_id, schedule_str, is_running) in configured {
            let schedule = parsed.entry(schedule_str.clone()).or_insert_with(|| {
                parse_cron(&schedule_str)
                    .inspect_err(|e| {
                        tracing::warn!("Invalid backup schedule for '{}': '{}' — {}", instance_id, schedule_str, e)
                    })
                    .ok()
            });
            // Due if a scheduled time fell between the previous check and now
            let due = schedule
                .as_ref()
                .and_then(|s| s.after(&last_check).next())
                .is_some_and(|next| next <= now);
            if !due {
                continue;
            }

            // Only back up the active server
            if !is_running {
                tracing::debug!("Skipping scheduled backup for '{}': not running", instance_id);
                continue;
            }

            tracing::info!("Running scheduled backup for '{}'", instance_id);
            tokio::spawn(trigger_backup(state.clone(), instance_id, true));
        }

        last_check = now;
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::instance::{lock_files, start_instance, stop_instance, tests::wait_for};

    /// Like Minecraft: confirms saves and exits on `stop`
    const SAVES_AND_STOPS: &str = "echo 'Done (1s)! For help, type \"help\"'\nwhile read l; do case \"$l\" in stop) exit 0;; save-all*) echo 'Saved the game';; esac; done\n";

    /// All these tests use the same instance id, and so the same backup folder
    static ONE_AT_A_TIME: Mutex<()> = Mutex::const_new(());

    /// Instance `a` with a mod, a world and no backups. Returns its server and instance folders.
    pub(crate) async fn instance(name: &str) -> (Arc<AppState>, PathBuf, PathBuf, tokio::sync::MutexGuard<'static, ()>) {
        let guard = ONE_AT_A_TIME.lock().await;
        let _ = fs::remove_dir_all(backup_dir("a"));
        let (state, server) = crate::instance::tests::server(&format!("backup-{name}"), SAVES_AND_STOPS);
        let meta = temp_dir("meta");
        state.instances.write().await.get_mut("a").unwrap().instance_dir = meta.clone();
        write(&server.join("world/level.dat"), "day 1");
        (state, server, meta, guard)
    }

    fn mod_list(name: &str) -> ModLock {
        toml::from_str(&format!(
            "[[mods]]\nname='{name}'\nmodrinth_project_id='p'\nmodrinth_version_id='v'\nversion_number='1'\nfilename='{name}.jar'\nsha512=''\n"
        )).unwrap()
    }

    #[tokio::test]
    async fn backups_never_overlap_and_block_starting() {
        let (state, _server, _, _guard) = instance("overlap").await;
        let reservation = reserve(&state, "a").await.unwrap();
        assert!(do_create_backup(&state, "a").await.unwrap_err().contains("already running"));
        assert!(start_instance(state.clone(), "a").await.is_err(), "not while a stopped server is backed up");
        assert!(lock_files(&state, "a").await.is_err());
        drop(reservation);

        let files = lock_files(&state, "a").await.unwrap();
        assert!(do_create_backup(&state, "a").await.is_err(), "not during an update");
        drop(files);
        do_create_backup(&state, "a").await.unwrap();
    }

    #[tokio::test]
    async fn running_backup_is_kept_only_if_the_server_keeps_running() {
        let (state, server, _, _guard) = instance("running").await;
        start_instance(state.clone(), "a").await.unwrap();
        assert!(do_create_backup(&state, "a").await.is_err(), "not while starting");
        wait_for(&state, InstanceStatus::Running).await;
        do_create_backup(&state, "a").await.unwrap();
        assert_eq!(list_backups("a").len(), 1);

        // Large enough that the archive is still being written when the server stops
        fs::write(server.join("world/big"), vec![7u8; 200 << 20]).unwrap();
        let mut events = state.log_tx.subscribe();
        let backup = tokio::spawn({ let state = state.clone(); async move { do_create_backup(&state, "a").await } });
        while !matches!(events.recv().await, Ok(WsEvent::LogLine { line, .. }) if line == "Saved the game") {}
        stop_instance(state.clone(), "a").await.unwrap();
        assert!(backup.await.unwrap().unwrap_err().contains("discarded"));
        assert_eq!(list_backups("a").len(), 1, "the spoiled archive is gone");
        fs::remove_dir_all(&server).unwrap();
    }

    #[tokio::test]
    async fn auto_restart_waits_for_a_backup() {
        let (state, server, _, _guard) = instance("autorestart").await;
        fs::write(server.join("run.sh"), "echo x >> starts\n[ $(wc -l < starts) = 1 ] && exit 1\nsleep 1\n").unwrap();
        start_instance(state.clone(), "a").await.unwrap();
        wait_for(&state, InstanceStatus::Crashed).await;
        let reservation = reserve(&state, "a").await.unwrap();
        let starts = || fs::read_to_string(server.join("starts")).unwrap().lines().count();
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert_eq!(starts(), 1);
        drop(reservation);
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(starts(), 2);
    }

    #[tokio::test]
    async fn restore_brings_back_the_mod_list_and_can_be_undone() {
        let (state, server, meta, _guard) = instance("undo").await;
        mod_mgr::write_lock(&meta, &mod_list("old")).unwrap();
        datapack_mgr::write_lock(&meta, &DatapackLock::default()).unwrap();
        let first = do_create_backup(&state, "a").await.unwrap();

        write(&server.join("world/level.dat"), "day 2");
        mod_mgr::write_lock(&meta, &mod_list("new")).unwrap();
        let outcome = restore_backup(&state, "a", &first.filename).await.unwrap();
        assert!(outcome.warnings.is_empty());
        assert_eq!(fs::read_to_string(server.join("world/level.dat")).unwrap(), "day 1");
        assert_eq!(mod_mgr::read_lock(&meta).mods[0].name, "old");

        let undo = list_backups("a").into_iter().find(|b| b.pinned).unwrap();
        assert!(undo.label.as_deref().unwrap().starts_with("Before restoring"));
        restore_backup(&state, "a", &undo.filename).await.unwrap();
        assert_eq!(fs::read_to_string(server.join("world/level.dat")).unwrap(), "day 2");
        assert_eq!(mod_mgr::read_lock(&meta).mods[0].name, "new");
    }

    #[tokio::test]
    async fn oldest_pinned_backup_survives_its_own_restore() {
        let (state, server, _, _guard) = instance("protect").await;
        let oldest = do_create_update_backup(&state, "a", "first".into()).await.unwrap();
        write(&server.join("world/level.dat"), "day 2");
        for _ in 1..KEEP_PINNED {
            do_create_update_backup(&state, "a", "later".into()).await.unwrap();
        }
        restore_backup(&state, "a", &oldest.filename).await.unwrap();
        assert_eq!(fs::read_to_string(server.join("world/level.dat")).unwrap(), "day 1");
    }

    #[tokio::test]
    async fn restore_stops_if_the_current_state_cannot_be_saved() {
        use std::os::unix::fs::PermissionsExt;
        let (state, server, _, _guard) = instance("unsaved").await;
        let backup = do_create_backup(&state, "a").await.unwrap();
        write(&server.join("world/level.dat"), "day 2");
        let set_mode = |mode| fs::set_permissions(backup_dir("a"), fs::Permissions::from_mode(mode)).unwrap();
        set_mode(0o555);
        let result = restore_backup(&state, "a", &backup.filename).await;
        set_mode(0o755);
        assert!(result.unwrap_err().contains("nothing was restored"));
        assert_eq!(fs::read_to_string(server.join("world/level.dat")).unwrap(), "day 2");
    }

    #[tokio::test]
    async fn world_only_restore_works_when_the_world_is_gone() {
        let (state, server, meta, _guard) = instance("lostworld").await;
        state.instances.write().await.get_mut("a").unwrap().config.backup =
            Some(crate::config::BackupConfig { world_only: true, ..Default::default() });
        let backup = do_create_backup(&state, "a").await.unwrap();
        mod_mgr::write_lock(&meta, &mod_list("new")).unwrap();
        fs::remove_dir_all(server.join("world")).unwrap();
        restore_backup(&state, "a", &backup.filename).await.unwrap();
        assert_eq!(fs::read_to_string(server.join("world/level.dat")).unwrap(), "day 1");
        assert_eq!(mod_mgr::read_lock(&meta).mods[0].name, "new", "a world restore leaves the mods alone");
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let d = std::env::temp_dir().join(format!("msm-backup-{}-{}-{}", tag, std::process::id(), nanos));
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn write(path: &Path, content: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }

    /// Relative path → content for every file under `dir`
    fn snapshot(dir: &Path) -> std::collections::BTreeMap<String, String> {
        fn walk(root: &Path, dir: &Path, out: &mut std::collections::BTreeMap<String, String>) {
            for e in fs::read_dir(dir).unwrap().flatten() {
                let p = e.path();
                if p.is_dir() { walk(root, &p, out) } else {
                    out.insert(p.strip_prefix(root).unwrap().to_string_lossy().into_owned(), fs::read_to_string(&p).unwrap_or_default());
                }
            }
        }
        let mut out = Default::default();
        walk(dir, dir, &mut out);
        out
    }

    fn manifest(world_only: bool) -> Vec<u8> {
        serde_json::to_vec(&Manifest {
            instance_id: "test".into(),
            world_only,
            settings: SettingsSnapshot {
                minecraft_version: "26.1".into(), loader: Some("fabric".into()), loader_version: Some("0.18.5".into()),
                modrinth_version_id: Some("old".into()), ftb_pack: None, java_path: None,
            },
            config: None,
            mods: None,
            datapacks: None,
        }).unwrap()
    }

    fn server() -> PathBuf {
        let s = temp_dir("server");
        write(&s.join("mods/pack-1.0.jar"), "old mod");
        write(&s.join("mods/removed-later.jar"), "gone after update");
        write(&s.join("config/pack.toml"), "setting = 1");
        write(&s.join("world/region/r.0.0.mca"), "old chunks");
        write(&s.join("run.sh"), "java old");
        s
    }

    #[test]
    fn full_restore_matches_backup_exactly() {
        let s = server();
        let before = snapshot(&s);
        let archive = temp_dir("out").join("b.tar.zst");
        create_tar_zst(&s, &archive, false, &manifest(false)).unwrap();

        // Simulate an update: add, change and delete files
        write(&s.join("mods/pack-2.0.jar"), "new mod");
        write(&s.join("config/pack.toml"), "setting = 2");
        write(&s.join("world/region/r.1.0.mca"), "newly explored, new format");
        fs::remove_file(s.join("mods/removed-later.jar")).unwrap();
        write(&s.join("run.sh"), "java new");

        let (m, world_only) = inspect_archive(&archive).unwrap();
        assert!(!world_only);
        assert_eq!(m.unwrap().settings.modrinth_version_id.as_deref(), Some("old"));
        clean_restore(&archive, &s, world_only).unwrap();

        assert_eq!(snapshot(&s), before, "server directory should match the backup exactly");
        assert!(!s.join(STAGING_DIR).exists() && !s.join(PREVIOUS_DIR).exists());
        assert!(!s.join(".msm").exists(), "manifest must not be extracted into the server");
    }

    #[test]
    fn failed_archive_leaves_nothing_behind() {
        let dir = temp_dir("partial");
        let output = dir.join("b.tar.zst");
        let failed = write_then_rename(&output, |partial| {
            fs::write(partial, "half an archive").unwrap();
            Err("disk full".to_string())
        });
        assert!(failed.is_err());
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);

        write_then_rename(&output, |partial| fs::write(partial, "x").map(|_| 1).map_err(|e| e.to_string())).unwrap();
        assert!(output.exists());

        write(&dir.join("a/c.tar.zst.partial"), "left by a crash");
        write(&dir.join("a/c.tar.zst"), "good");
        remove_partial_archives(&dir);
        assert_eq!(snapshot(&dir.join("a")).into_keys().collect::<Vec<_>>(), ["c.tar.zst"]);
    }

    #[test]
    fn world_only_restore_leaves_other_files() {
        let s = server();
        let archive = temp_dir("out").join("w.tar.zst");
        create_tar_zst(&s, &archive, true, &manifest(true)).unwrap();

        write(&s.join("world/region/r.1.0.mca"), "newer chunk");
        write(&s.join("mods/pack-2.0.jar"), "new mod");

        let (_, world_only) = inspect_archive(&archive).unwrap();
        assert!(world_only);
        clean_restore(&archive, &s, world_only).unwrap();

        assert!(!s.join("world/region/r.1.0.mca").exists(), "world replaced by the backup's");
        assert!(s.join("world/region/r.0.0.mca").exists());
        assert!(s.join("mods/pack-2.0.jar").exists(), "non-world files untouched");
    }

    #[test]
    fn world_only_uses_level_name() {
        let s = temp_dir("server");
        write(&s.join("server.properties"), "motd=hi\nlevel-name=Crooked\n");
        write(&s.join("Crooked/region/r.0.0.mca"), "old chunks");
        write(&s.join("Crooked_nether/region/r.0.0.mca"), "nether");
        write(&s.join("mods/pack.jar"), "mod");
        let archive = temp_dir("out").join("w.tar.zst");
        create_tar_zst(&s, &archive, true, &manifest(true)).unwrap();

        write(&s.join("Crooked/region/r.1.0.mca"), "newer chunk");
        write(&s.join("mods/pack-2.0.jar"), "new mod");
        clean_restore(&archive, &s, true).unwrap();

        assert!(s.join("Crooked/region/r.0.0.mca").exists());
        assert!(!s.join("Crooked/region/r.1.0.mca").exists(), "world replaced by the backup's");
        assert!(s.join("Crooked_nether/region/r.0.0.mca").exists());
        assert!(s.join("mods/pack-2.0.jar").exists(), "non-world files untouched");

        // No world folder at all: refuse rather than save an empty backup
        fs::remove_dir_all(s.join("Crooked")).unwrap();
        fs::remove_dir_all(s.join("Crooked_nether")).unwrap();
        let empty = temp_dir("out").join("e.tar.zst");
        assert!(create_tar_zst(&s, &empty, true, &manifest(true)).is_err());
        assert!(!empty.exists());
    }

    #[test]
    fn classifies_legacy_backups_without_manifest() {
        let s = server();
        let out = temp_dir("out");
        // Old-format archives: same as today's minus the manifest entry
        for (name, world_only) in [("full.tar.zst", false), ("world.tar.zst", true)] {
            let path = out.join(name);
            let enc = zstd::Encoder::new(File::create(&path).unwrap(), 3).unwrap();
            let mut tar = tar::Builder::new(enc);
            if world_only { tar.append_dir_all("world", s.join("world")).unwrap(); } else { tar.append_dir_all(".", &s).unwrap(); }
            tar.into_inner().unwrap().finish().unwrap();
            let (m, detected) = inspect_archive(&path).unwrap();
            assert!(m.is_none());
            assert_eq!(detected, world_only, "{name}");
        }
    }

    #[test]
    fn failed_restore_leaves_server_untouched() {
        let s = server();
        let before = snapshot(&s);
        let bogus = temp_dir("out").join("broken.tar.zst");
        fs::write(&bogus, b"not an archive").unwrap();
        assert!(clean_restore(&bogus, &s, false).is_err());
        assert_eq!(snapshot(&s), before);
    }
}
