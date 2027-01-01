//! Making a new server from a backup: one of MSM's own, or an uploaded archive.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures_util::StreamExt;
use serde::Serialize;
use tokio::io::AsyncWriteExt;

use crate::backup::{self, Manifest};
use crate::config::{InstanceConfig, InstanceMeta, ServerConfig, data_dir};
use crate::state::{AppState, InstanceInfo, WsEvent};
use crate::{disk, instance_admin, layout};

#[derive(Debug, Serialize)]
pub struct NewServer {
    pub instance: InstanceInfo,
    /// What the user should check, e.g. when the backup didn't record something
    pub warnings: Vec<String>,
}

/// The new server's ID, if the name is usable and free.
pub async fn check_name(state: &AppState, display_name: &str) -> Result<String, String> {
    let id = instance_admin::slugify(display_name);
    if id.is_empty() {
        return Err("Enter a name with letters or numbers".to_string());
    }
    if state.instances.read().await.contains_key(&id) || layout::instance_dir(&id).exists() {
        return Err(format!("A server named '{}' already exists", id));
    }
    Ok(id)
}

/// Unpacks the backup into a new instance and adds it to MSM, stopped.
pub async fn create(state: &Arc<AppState>, archive: &Path, display_name: &str) -> Result<NewServer, String> {
    let display_name = display_name.trim();
    let id = check_name(state, display_name).await?;
    let instance_dir = layout::instance_dir(&id);

    let (source, read_space, target) = (archive.to_path_buf(), state.disk_space, instance_dir.clone());
    let manifest = blocking(move || check_archive(&source, read_space, &target)).await?;

    // Fails if it exists, so two restores can't end up in one folder
    let claimed = instance_dir.clone();
    blocking(move || {
        std::fs::create_dir_all(claimed.parent().unwrap_or(&claimed))
            .and_then(|_| std::fs::create_dir(&claimed))
            .map_err(|e| format!("Failed to create '{}': {}", claimed.display(), e))
    })
    .await?;

    let result = fill(state, archive, &id, display_name, manifest).await;
    if result.is_err() && let Err(e) = tokio::fs::remove_dir_all(&instance_dir).await {
        tracing::warn!("Couldn't remove the unfinished '{}': {}", instance_dir.display(), e);
    }
    result
}

async fn blocking<T: Send + 'static>(work: impl FnOnce() -> Result<T, String> + Send + 'static) -> Result<T, String> {
    tokio::task::spawn_blocking(work).await.unwrap_or_else(|e| Err(format!("Task failed: {}", e)))
}

/// Reads the whole archive before anything is written: it must be intact, hold a whole server
/// and fit on the disk.
fn check_archive(archive: &Path, read_space: disk::SpaceReader, target: &Path) -> Result<Option<Manifest>, String> {
    let (manifest, world_only) = backup::inspect_archive(archive)?;
    if world_only {
        return Err("This backup only has the world, so a server can't be made from it. Restore it into an existing server instead.".to_string());
    }
    let mut size = 0;
    for entry in backup::open_archive(archive)?.entries().map_err(|e| format!("Failed to read backup: {}", e))? {
        size += entry.map_err(|e| format!("Failed to read backup: {}", e))?.size();
    }
    disk::ensure_fits(read_space, "this server", &[(target, size)])?;
    Ok(manifest)
}

async fn fill(state: &Arc<AppState>, archive: &Path, id: &str, display_name: &str, manifest: Option<Manifest>) -> Result<NewServer, String> {
    let (instance_dir, server) = (layout::instance_dir(id), layout::server_dir(id));
    let (from, to) = (archive.to_path_buf(), server.clone());
    blocking(move || {
        std::fs::create_dir(&to).map_err(|e| format!("Failed to create '{}': {}", to.display(), e))?;
        backup::unpack(&from, &to)
    })
    .await?;

    let mut warnings = Vec::new();
    if manifest.as_ref().is_none_or(|m| m.config.is_none()) {
        warnings.push("This older backup doesn't have all of MSM's settings. Check memory, schedules and alerts in Settings.".to_string());
    }
    let mut config = new_config(manifest.as_ref(), &server)?;
    config.instance.name = id.to_string();
    config.instance.display_name = Some(display_name.to_string());
    config.server.path = server.clone();
    replace_missing_java(&mut config, &mut warnings).await;
    unshare_used_link(state, &mut config, &mut warnings).await;
    let is_copy = match &manifest {
        Some(m) => state.instances.read().await.contains_key(&m.instance_id),
        None => false,
    };
    if let Some(backup) = config.backup.as_mut().filter(|b| b.cloud && is_copy) {
        backup.cloud = false;
        warnings.push("Cloud uploads are off, because the original server still has them.".to_string());
    }

    let (mods, datapacks) = manifest.map_or((None, None), |m| (m.mods, m.datapacks));
    if let Err(e) = backup::restore_mod_list(state, &server, &instance_dir, mods).await {
        warnings.push(format!("The mod list couldn't be made ({}). Scan the mods folder later.", e));
    }
    if let Err(e) = backup::restore_datapack_list(state, &server, &instance_dir, datapacks).await {
        warnings.push(format!("The datapack list couldn't be made ({}). Scan the datapacks folder later.", e));
    }

    let instance = instance_admin::register(state, id.to_string(), config).await?;
    let _ = state.log_tx.send(WsEvent::InstanceAdded { instance: instance.clone() });
    tracing::info!("Made '{}' from the backup '{}'", id, archive.display());
    Ok(NewServer { instance, warnings })
}

/// The backed-up settings. Older backups only have some of them, or none; the rest is read from
/// the server's files.
fn new_config(manifest: Option<&Manifest>, server: &Path) -> Result<InstanceConfig, String> {
    let Some(manifest) = manifest else {
        return crate::config::auto_detect_config(server)
            .ok_or_else(|| "This isn't a server backup MSM can use: it has no run.sh".to_string());
    };
    if let Some(config) = &manifest.config {
        return Ok(config.clone());
    }
    let settings = &manifest.settings;
    Ok(InstanceConfig::new(
        InstanceMeta {
            name: manifest.instance_id.clone(),
            display_name: None,
            minecraft_version: settings.minecraft_version.clone(),
            loader: settings.loader.clone(),
            loader_version: settings.loader_version.clone(),
            port: crate::config::read_port(server),
            modrinth_project_id: None,
            modrinth_version_id: settings.modrinth_version_id.clone(),
            ftb_pack: settings.ftb_pack.clone(),
        },
        ServerConfig { path: server.to_path_buf(), java_opts: None, java_path: settings.java_path.clone() },
    ))
}

/// The backup may come from a machine with Java installed elsewhere.
async fn replace_missing_java(config: &mut InstanceConfig, warnings: &mut Vec<String>) {
    let Some(java) = config.server.java_path.clone().filter(|java| java.contains('/') && !Path::new(java).exists()) else {
        return;
    };
    config.server.java_path = crate::java::pick_for_minecraft(&config.instance.minecraft_version, |_| {}).await;
    warnings.push(format!(
        "The backup's Java ({}) isn't on this machine, so {} is used instead.",
        java, config.server.java_path.as_deref().unwrap_or("the system's default Java")
    ));
}

/// A server that replaces a deleted one keeps its player link; a second copy can't share it.
async fn unshare_used_link(state: &AppState, config: &mut InstanceConfig, warnings: &mut Vec<String>) {
    let Some(sharing) = config.distribution.as_mut().filter(|d| !d.token.is_empty()) else { return };
    let instances = state.instances.read().await;
    let is_used = instances.values().any(|i| i.config.distribution.as_ref().is_some_and(|d| d.token == sharing.token));
    if !is_used {
        return;
    }
    if sharing.enabled {
        warnings.push("Mod sharing is off, because the original server uses the same link.".to_string());
    }
    sharing.enabled = false;
    sharing.token.clear();
}

// ── Uploads ───────────────────────────────────────────────────────────────────

pub fn uploads_dir() -> PathBuf {
    data_dir().join("cache").join("uploads")
}

/// Removes uploads that were in progress when MSM was killed.
pub fn remove_leftover_uploads() {
    let dir = uploads_dir();
    if dir.exists() && let Err(e) = std::fs::remove_dir_all(&dir) {
        tracing::warn!("Couldn't remove '{}': {}", dir.display(), e);
    }
}

/// A received archive in a folder of its own, deleted when dropped — also when the browser
/// disconnects halfway.
pub struct Upload(PathBuf);

impl Upload {
    /// Creates the folder for a file called `filename`.
    pub fn new(filename: &str) -> Result<Self, String> {
        let dir = uploads_dir().join(chrono::Utc::now().timestamp_micros().to_string());
        std::fs::create_dir_all(&dir).map_err(|e| format!("Couldn't create '{}': {}", dir.display(), e))?;
        Ok(Upload(dir.join(filename)))
    }

    pub fn path(&self) -> &Path {
        &self.0
    }

    pub fn dir(&self) -> &Path {
        self.0.parent().unwrap_or(&self.0)
    }
}

impl Drop for Upload {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(self.dir());
    }
}

/// Saves the request body to a file. `size` is what the browser announced.
pub async fn receive_upload(state: &AppState, body: axum::body::Body, size: Option<u64>) -> Result<Upload, String> {
    let dir = uploads_dir();
    disk::ensure_fits(state.disk_space, "this upload", &[(&dir, size.unwrap_or(0))])?;
    let context = |e: std::io::Error| format!("Couldn't save the upload: {}", e);
    let upload = Upload::new("upload.tar.zst")?;
    let mut file = tokio::fs::File::create_new(&upload.0).await.map_err(context)?;
    let mut chunks = body.into_data_stream();
    while let Some(chunk) = chunks.next().await {
        let chunk = chunk.map_err(|e| format!("The upload was interrupted: {}", e))?;
        file.write_all(&chunk).await.map_err(context)?;
    }
    file.flush().await.map_err(context)?;
    Ok(upload)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backup::tests::instance;
    use crate::config::{BackupConfig, DistributionConfig};

    async fn backup_of_a(state: &AppState) -> PathBuf {
        let info = backup::do_create_backup(state, "a").await.unwrap();
        backup::backup_path("a", &info.filename).unwrap()
    }

    #[tokio::test]
    async fn new_server_has_the_files_lists_and_all_settings() {
        let (state, _, meta, _guard) = instance("asnew").await;
        let _ = std::fs::remove_dir_all(layout::instance_dir("my-copy"));
        std::fs::write(meta.join("mods.lock.toml"), "mods = []\n").unwrap();
        {
            let mut instances = state.instances.write().await;
            let config = &mut instances.get_mut("a").unwrap().config;
            config.server.java_opts = Some("-Xmx6G".into());
            config.server.java_path = Some("/no/such/java".into());
            config.instance.port = 25570;
            config.distribution = Some(DistributionConfig { enabled: true, token: "secret".into(), ..Default::default() });
        }
        let archive = backup_of_a(&state).await;

        let made = create(&state, &archive, "My Copy").await.unwrap();
        assert_eq!((made.instance.id.as_str(), made.instance.port), ("my-copy", 25570));
        assert_eq!(made.warnings.len(), 2, "Java and the link: {:?}", made.warnings);
        assert_eq!(std::fs::read_to_string(layout::server_dir("my-copy").join("world/level.dat")).unwrap(), "day 1");
        assert!(layout::instance_dir("my-copy").join("mods.lock.toml").exists());
        {
            let instances = state.instances.read().await;
            let config = &instances["my-copy"].config;
            assert_eq!(config.server.java_opts.as_deref(), Some("-Xmx6G"));
            assert_eq!(config.server.path, layout::server_dir("my-copy"));
            assert_eq!(config.restart.as_ref().unwrap().delay_secs, 1);
            assert!(!config.distribution.as_ref().unwrap().enabled);
        }
        assert!(create(&state, &archive, "My Copy").await.unwrap_err().contains("already exists"));

        // With the original gone, its link carries over
        state.instances.write().await.remove("a");
        let _ = std::fs::remove_dir_all(layout::instance_dir("successor"));
        create(&state, &archive, "Successor").await.unwrap();
        assert_eq!(state.instances.read().await["successor"].config.distribution.as_ref().unwrap().token, "secret");
        let groups = backup::list_all_backups(&state).await;
        assert!(groups.iter().any(|g| g.instance_id == "a" && g.display_name.is_none()));
    }

    #[tokio::test]
    async fn unusable_backups_leave_nothing_behind() {
        let (state, server, _, _guard) = instance("asnew-bad").await;
        let _ = std::fs::remove_dir_all(layout::instance_dir("bad"));
        let broken = server.join("broken.tar.zst");
        std::fs::write(&broken, "not an archive").unwrap();
        assert!(create(&state, &broken, "Bad").await.is_err());

        state.instances.write().await.get_mut("a").unwrap().config.backup = Some(BackupConfig { world_only: true, ..Default::default() });
        let world = backup_of_a(&state).await;
        assert!(create(&state, &world, "Bad").await.unwrap_err().contains("only has the world"));
        assert!(!layout::instance_dir("bad").exists());
        assert!(backup::backup_path("../backups/a", "x").is_err());
    }

    #[tokio::test]
    async fn upload_is_saved_and_removed_after_use() {
        let (state, _, _, _guard) = instance("upload").await;
        let upload = receive_upload(&state, axum::body::Body::from("data"), Some(4)).await.unwrap();
        let path = upload.path().to_path_buf();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "data");
        drop(upload);
        assert!(!path.exists());
    }
}
