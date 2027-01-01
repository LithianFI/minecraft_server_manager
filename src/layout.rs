//! Where an instance's files live.
//!
//! An instance is one folder, `instances/<id>/`: MSM's own files (msm.toml, mod lists, caches) with
//! the server's files in `server/` below them, so a restore can replace those without touching
//! MSM's. Servers the user keeps elsewhere stay there. Backups are in `backups/<id>/`, so deleting
//! an instance's folder doesn't take its backups along.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use crate::config::{InstanceConfig, data_dir};
use crate::state::InstanceState;

const SERVER_DIR: &str = "server";
/// Server files being moved into `server/`; left behind only if MSM is killed meanwhile
const MOVING_DIR: &str = ".msm-moving";
/// MSM's files in an instance folder; everything else in a dropped-in server folder is the server's
const MSM_FILES: &[&str] = &["msm.toml", "mods.lock.toml", "datapacks.lock.toml"];

pub fn instance_dir(id: &str) -> PathBuf {
    data_dir().join("instances").join(id)
}

/// Where a server's files go unless the user picks another folder.
pub fn server_dir(id: &str) -> PathBuf {
    instance_dir(id).join(SERVER_DIR)
}

/// Older MSM versions kept server files here; now it holds those of servers removed from MSM.
fn detached_servers_dir() -> PathBuf {
    data_dir().join("servers")
}

/// A free folder in `servers/` for the files of a server being removed from MSM.
pub fn new_detached_dir(id: &str) -> PathBuf {
    let root = detached_servers_dir();
    let numbered = (2..).map(|n| format!("{}-{}", id, n));
    std::iter::once(id.to_string())
        .chain(numbered)
        .map(|name| root.join(name))
        .find(|dir| !dir.exists())
        .expect("one of endless names is free")
}

/// A server folder dropped into `instances/` has its files next to MSM's; moves them to `server/`.
pub fn separate_server_files(instance_dir: &Path, config: &mut InstanceConfig) {
    if config.server.path != instance_dir {
        return;
    }
    let server = instance_dir.join(SERVER_DIR);
    // Already moved if MSM was killed before it saved the new path
    let is_moved = server.join("run.sh").exists() && !instance_dir.join("run.sh").exists();
    if !is_moved && let Err(e) = move_server_files(instance_dir, &server) {
        tracing::warn!("Couldn't move the server files of '{}' into '{}': {}", instance_dir.display(), server.display(), e);
        return;
    }
    config.server.path = server;
    if let Err(e) = config.save(instance_dir) {
        tracing::warn!("'{}': {}", instance_dir.display(), e);
    }
}

/// Goes through a temporary folder, because the server may have a `server` folder of its own.
fn move_server_files(instance_dir: &Path, server: &Path) -> std::io::Result<()> {
    let moving = instance_dir.join(MOVING_DIR);
    std::fs::create_dir_all(&moving)?;
    let mut moved = Vec::new();
    let result = (|| {
        for entry in std::fs::read_dir(instance_dir)? {
            let name = entry?.file_name();
            if name == MOVING_DIR || MSM_FILES.iter().any(|f| name == *f) {
                continue;
            }
            std::fs::rename(instance_dir.join(&name), moving.join(&name))?;
            moved.push(name);
        }
        std::fs::rename(&moving, server)
    })();
    if result.is_err() {
        for name in &moved {
            let _ = std::fs::rename(moving.join(name), instance_dir.join(name));
        }
        let _ = std::fs::remove_dir(&moving);
    }
    result
}

/// Moves servers from `servers/<name>/`, where older MSM versions kept them, into their instance's
/// folder. Only called at startup, when no server is running. One that can't be moved keeps
/// working where it is.
pub fn adopt_detached_servers(instances: &mut HashMap<String, InstanceState>) {
    let paths: Vec<PathBuf> = instances.values().map(|i| i.config.server.path.clone()).collect();
    for inst in instances.values_mut() {
        let old = inst.config.server.path.clone();
        if old.parent() != Some(detached_servers_dir().as_path()) {
            continue;
        }
        let users = paths.iter().filter(|p| p.starts_with(&old)).count();
        if users > 1 {
            tracing::info!("'{}' stays in '{}', because another server uses it too", inst.id, old.display());
            continue;
        }
        match adopt(&old, &inst.instance_dir, &mut inst.config) {
            Ok(true) => tracing::info!("Moved the server files of '{}' into '{}'", inst.id, inst.config.server.path.display()),
            Ok(false) => {}
            Err(e) => tracing::warn!("'{}' stays in '{}': {}", inst.id, old.display(), e),
        }
    }
}

/// Returns whether the config now points into the instance's folder.
fn adopt(old: &Path, instance_dir: &Path, config: &mut InstanceConfig) -> Result<bool, String> {
    let new = instance_dir.join(SERVER_DIR);
    let old_type = std::fs::symlink_metadata(old).ok().map(|m| m.file_type());
    let needs_move = match old_type {
        // A link or the like is the user's own arrangement
        Some(t) if !t.is_dir() => return Ok(false),
        Some(_) if new.exists() => return Err(format!("'{}' already exists", new.display())),
        Some(_) => true,
        // Already moved if MSM was killed before it saved the new path
        None if new.is_dir() => false,
        None => return Ok(false),
    };
    if needs_move {
        std::fs::rename(old, &new).map_err(|e| format!("couldn't move it: {}", e))?;
    }
    config.server.path = new.clone();
    config.save(instance_dir).inspect_err(|_| {
        config.server.path = old.to_path_buf();
        if needs_move {
            let _ = std::fs::rename(&new, old);
        }
    })?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::load_instance_dir;

    fn write(path: &Path, content: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }

    fn clean(ids: &[&str]) {
        for id in ids {
            let _ = std::fs::remove_dir_all(instance_dir(id));
            let _ = std::fs::remove_dir_all(detached_servers_dir().join(id));
        }
    }

    /// An instance as older versions stored it: an absolute path into `servers/`
    async fn old_instance(id: &str, server: &Path) -> (String, InstanceState) {
        write(&server.join("run.sh"), "run");
        write(&server.join("world/level.dat"), id);
        write(&instance_dir(id).join("msm.toml"), &format!(
            "[instance]\nname='{id}'\nminecraft_version='1.21.1'\nloader_version='1'\nport=25565\n[server]\npath='{}'\n", server.display()
        ));
        load_instance_dir(&instance_dir(id)).await.unwrap()
    }

    fn saved_path(id: &str) -> String {
        let toml: toml::Value = toml::from_str(&std::fs::read_to_string(instance_dir(id).join("msm.toml")).unwrap()).unwrap();
        toml["server"]["path"].as_str().unwrap().to_string()
    }

    #[tokio::test]
    async fn old_servers_move_into_their_instance_folder() {
        clean(&["l-old"]);
        let old = detached_servers_dir().join("l-old");
        let mut instances = HashMap::from([old_instance("l-old", &old).await]);
        adopt_detached_servers(&mut instances);
        assert!(!old.exists());
        assert_eq!(instances["l-old"].config.server.path, server_dir("l-old"));
        assert_eq!(std::fs::read_to_string(server_dir("l-old").join("world/level.dat")).unwrap(), "l-old");
        assert_eq!(saved_path("l-old"), "server", "relative, so the folder can be moved");
        let (_, reloaded) = load_instance_dir(&instance_dir("l-old")).await.unwrap();
        assert_eq!(reloaded.config.server.path, server_dir("l-old"));
    }

    #[tokio::test]
    async fn interrupted_move_is_completed() {
        clean(&["l-killed"]);
        let old = detached_servers_dir().join("l-killed");
        let mut instances = HashMap::from([old_instance("l-killed", &old).await]);
        std::fs::rename(&old, server_dir("l-killed")).unwrap();
        adopt_detached_servers(&mut instances);
        assert_eq!(saved_path("l-killed"), "server");
    }

    #[tokio::test]
    async fn shared_linked_and_custom_servers_stay() {
        clean(&["l-one", "l-two", "l-link", "l-custom"]);
        let shared = detached_servers_dir().join("l-one");
        let custom = std::env::temp_dir().join(format!("msm-layout-custom-{}", std::process::id()));
        let link = detached_servers_dir().join("l-link");
        let _ = std::fs::remove_file(&link);
        std::fs::create_dir_all(&custom).unwrap();
        std::fs::create_dir_all(detached_servers_dir()).unwrap();
        std::os::unix::fs::symlink(&custom, &link).unwrap();
        let mut instances = HashMap::from([
            old_instance("l-one", &shared).await,
            old_instance("l-two", &shared).await,
            old_instance("l-link", &link).await,
            old_instance("l-custom", &custom).await,
        ]);
        adopt_detached_servers(&mut instances);
        for (id, path) in [("l-one", &shared), ("l-two", &shared), ("l-link", &link), ("l-custom", &custom)] {
            assert_eq!(&instances[id].config.server.path, path);
            assert!(path.join("run.sh").exists());
        }
        std::fs::remove_file(&link).unwrap();
        std::fs::remove_dir_all(&custom).unwrap();
    }

    #[tokio::test]
    async fn dropped_in_server_folder_is_separated() {
        clean(&["l-drop"]);
        let dir = instance_dir("l-drop");
        write(&dir.join("run.sh"), "java @libraries/net/neoforged/neoforge/21.1.172/unix_args.txt");
        write(&dir.join("server/own.txt"), "the server's own folder");
        let (_, inst) = load_instance_dir(&dir).await.unwrap();
        assert_eq!(inst.config.server.path, server_dir("l-drop"));
        assert!(server_dir("l-drop").join("run.sh").exists());
        assert!(server_dir("l-drop").join("server/own.txt").exists());
        assert!(!dir.join("run.sh").exists() && !dir.join(MOVING_DIR).exists());
        assert_eq!(saved_path("l-drop"), "server");
        assert_eq!(inst.config.instance.minecraft_version, "1.21.1");
    }

    #[test]
    fn detached_names_do_not_collide() {
        clean(&["l-kept", "l-kept-2"]);
        let first = new_detached_dir("l-kept");
        std::fs::create_dir_all(&first).unwrap();
        assert_eq!(new_detached_dir("l-kept"), detached_servers_dir().join("l-kept-2"));
        clean(&["l-kept"]);
    }
}
