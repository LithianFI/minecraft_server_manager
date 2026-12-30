//! Looks once a day for newer versions of what each server runs. It only tells; updating stays
//! up to the admin.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::modpack::{PackRef, PackVersionInfo, PackVersions};
use crate::state::{AppState, InstanceInfo, WsEvent};
use crate::{datapack_mgr, mod_mgr, pack_update, setup};

const CHECK_INTERVAL_SECS: i64 = 24 * 3600;
const RETRY_SECS: i64 = 3600;
/// Gives the network time to come up after a reboot
const STARTUP_DELAY: Duration = Duration::from_secs(60);
const LOOK_EVERY: Duration = Duration::from_secs(600);
const STATE_FILE: &str = "update-check.json";

/// One check at a time, so an older result can't replace a newer one
static CHECKING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Pack,
    Loader,
    Mod,
    Datapack,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AvailableUpdate {
    pub kind: Kind,
    pub name: String,
    pub from: String,
    pub to: String,
}

/// Kept in the instance folder, so nothing is checked or announced again after a restart.
#[derive(Debug, Default, Serialize, Deserialize)]
struct LastCheck {
    checked_at: i64,
    updates: Vec<AvailableUpdate>,
}

fn read_last(instance_dir: &Path) -> LastCheck {
    std::fs::read(instance_dir.join(STATE_FILE))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

fn write_last(instance_dir: &Path, last: &LastCheck) -> Result<(), String> {
    let bytes = serde_json::to_vec_pretty(last).map_err(|e| e.to_string())?;
    std::fs::write(instance_dir.join(STATE_FILE), bytes).map_err(|e| format!("Failed to save {}: {}", STATE_FILE, e))
}

pub fn start_checker(state: Arc<AppState>) {
    tokio::spawn(run_checker(state));
}

async fn run_checker(state: Arc<AppState>) {
    let mut shown = HashSet::new();
    let mut retry_at: HashMap<String, i64> = HashMap::new();
    let mut pause = STARTUP_DELAY;
    loop {
        show_saved(&state, &mut shown).await;
        tokio::time::sleep(pause).await;
        pause = LOOK_EVERY;
        let now = chrono::Utc::now().timestamp();
        for id in due(&state, now).await {
            if retry_at.get(&id).is_some_and(|at| *at > now) {
                continue;
            }
            if let Err(e) = check(&state, &id).await {
                tracing::warn!("Update check of '{}' failed: {}", id, e);
                retry_at.insert(id, now + RETRY_SECS);
            }
        }
    }
}

/// Shows what the last check found for servers that weren't loaded before.
async fn show_saved(state: &AppState, shown: &mut HashSet<String>) {
    let mut instances = state.instances.write().await;
    shown.retain(|id| instances.contains_key(id));
    for inst in instances.values_mut() {
        if !shown.insert(inst.id.clone()) || !inst.available_updates.is_empty() {
            continue;
        }
        inst.available_updates = read_last(&inst.instance_dir).updates;
        if !inst.available_updates.is_empty() {
            let _ = state.log_tx.send(WsEvent::InstanceUpdated { instance: InstanceInfo::from(&*inst) });
        }
    }
}

async fn due(state: &AppState, now: i64) -> Vec<String> {
    let instances = state.instances.read().await;
    instances
        .values()
        .filter(|i| now - read_last(&i.instance_dir).checked_at >= CHECK_INTERVAL_SECS)
        .map(|i| i.id.clone())
        .collect()
}

/// Checks again after an update or restore changed what's installed.
pub fn recheck(state: Arc<AppState>, instance_id: String) {
    tokio::spawn(async move {
        // If this check fails, the daily one is due right away
        if let Some(inst) = state.instances.read().await.get(&instance_id) {
            let last = LastCheck { checked_at: 0, ..read_last(&inst.instance_dir) };
            if let Err(e) = write_last(&inst.instance_dir, &last) {
                tracing::warn!("{}", e);
            }
        }
        if let Err(e) = check(&state, &instance_id).await {
            tracing::warn!("Update check of '{}' failed: {}", instance_id, e);
        }
    });
}

async fn check(state: &Arc<AppState>, id: &str) -> Result<(), String> {
    let _one_at_a_time = CHECKING.lock().await;
    let updates = find_updates(state, id).await?;
    store(state, id, updates).await
}

async fn store(state: &AppState, id: &str, updates: Vec<AvailableUpdate>) -> Result<(), String> {
    let mut instances = state.instances.write().await;
    let Some(inst) = instances.get_mut(id) else { return Ok(()) };
    let known = read_last(&inst.instance_dir).updates;
    let last = LastCheck { checked_at: chrono::Utc::now().timestamp(), updates };
    write_last(&inst.instance_dir, &last)?;
    let new: Vec<AvailableUpdate> = last.updates.iter().filter(|u| !is_known(u, &known)).cloned().collect();
    if inst.available_updates != last.updates {
        inst.available_updates = last.updates;
        let _ = state.log_tx.send(WsEvent::InstanceUpdated { instance: InstanceInfo::from(&*inst) });
    }
    if !new.is_empty() {
        let _ = state.log_tx.send(WsEvent::UpdatesFound { instance_id: id.to_string(), updates: new });
    }
    Ok(())
}

fn is_known(update: &AvailableUpdate, known: &[AvailableUpdate]) -> bool {
    known.iter().any(|k| (k.kind, &k.name, &k.to) == (update.kind, &update.name, &update.to))
}

// ── What's new ────────────────────────────────────────────────────────────────

async fn find_updates(state: &Arc<AppState>, id: &str) -> Result<Vec<AvailableUpdate>, String> {
    let (meta, dir) = {
        let instances = state.instances.read().await;
        let inst = instances.get(id).ok_or_else(|| format!("Instance '{}' not found", id))?;
        (inst.config.instance.clone(), inst.instance_dir.clone())
    };
    let client = &state.http_client;
    let minecraft = &meta.minecraft_version;
    let loader = meta.loader.as_deref().unwrap_or_default();
    let mut updates = Vec::new();

    // The modpack decides which loader and pack mods to use
    let pack = meta.pack();
    match &pack {
        Some(pack) => updates.extend(pack_update_of(&pack.list_versions(client).await?, minecraft, loader)),
        None => updates.extend(loader_update(client, loader, minecraft, meta.loader_version.as_deref()).await?),
    }
    if pack.as_ref().is_none_or(|p: &PackRef| p.installed_version().is_some()) {
        let mods = mod_mgr::check_updates(client, &mod_mgr::read_lock(&dir), minecraft, loader).await?;
        if !mods.is_empty() {
            let from_pack = pack_update::pack_projects(state, id).await?;
            updates.extend(mods.into_iter().filter(|m| !from_pack.contains(&m.project_id)).map(|m| AvailableUpdate {
                kind: Kind::Mod, name: m.name, from: m.installed_version_number, to: m.latest_version_number,
            }));
        }
    }
    let datapacks = datapack_mgr::check_updates(client, &datapack_mgr::read_lock(&dir), minecraft).await?;
    updates.extend(datapacks.into_iter().map(|d| AvailableUpdate {
        kind: Kind::Datapack, name: d.name, from: d.installed_version_number, to: d.latest_version_number,
    }));
    Ok(updates)
}

/// The newest pack version for the same Minecraft version and loader. Test versions only count
/// for servers already on one.
fn pack_update_of(pack: &PackVersions, minecraft: &str, loader: &str) -> Option<AvailableUpdate> {
    let installed_id = pack.installed_version_id.as_ref()?;
    let position = pack.versions.iter().position(|v| &v.id == installed_id)?;
    let installed = &pack.versions[position];
    let fits = |v: &&PackVersionInfo| {
        v.game_versions.iter().any(|g| g == minecraft)
            && (v.loaders.is_empty() || v.loaders.iter().any(|l| l.eq_ignore_ascii_case(loader)))
            && !v.is_archived()
            && (!v.is_test_version() || installed.is_test_version())
    };
    pack.versions[..position].iter().find(fits).map(|newest| AvailableUpdate {
        kind: Kind::Pack,
        name: pack.title.clone(),
        from: installed.version_number.clone(),
        to: newest.version_number.clone(),
    })
}

async fn loader_update(client: &reqwest::Client, loader: &str, minecraft: &str, installed: Option<&str>) -> Result<Option<AvailableUpdate>, String> {
    let Some(installed) = installed.filter(|_| matches!(loader, "neoforge" | "forge" | "fabric")) else { return Ok(None) };
    let versions = setup::list_versions(client, loader).await?;
    let builds = versions.into_iter().find(|v| v.minecraft == minecraft).map(|v| v.loaders).unwrap_or_default();
    Ok(newer_build(&builds, installed).map(|to| AvailableUpdate {
        kind: Kind::Loader, name: setup::loader_name(loader).to_string(), from: installed.to_string(), to,
    }))
}

/// `builds` is newest first. Betas only count for servers already on one.
fn newer_build(builds: &[String], installed: &str) -> Option<String> {
    let is_beta = |v: &str| v.contains('-');
    let number = |v: &str| setup::version_key(v.split('-').next().unwrap_or(v));
    builds
        .iter()
        .find(|v| !is_beta(v) || is_beta(installed))
        .filter(|v| number(v) > number(installed) || (number(v) == number(installed) && is_beta(installed) && !is_beta(v)))
        .cloned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn version(id: &str, minecraft: &str, loader: &str, channel: &str) -> PackVersionInfo {
        PackVersionInfo {
            id: id.into(), name: id.into(), version_number: id.into(), game_versions: vec![minecraft.into()],
            loaders: vec![loader.into()], channel: channel.into(), date_published: String::new(),
        }
    }

    fn newest_after(installed: &str, versions: Vec<PackVersionInfo>) -> Option<String> {
        let pack = PackVersions { title: "P".into(), installed_version_id: Some(installed.into()), versions };
        pack_update_of(&pack, "1.21.1", "fabric").map(|u| u.to)
    }

    #[test]
    fn finds_pack_versions_that_fit_the_server() {
        let versions = || vec![
            version("6", "1.21.4", "fabric", "release"),
            version("5", "1.21.1", "neoforge", "release"),
            version("withdrawn", "1.21.1", "fabric", "archived"),
            version("4", "1.21.1", "fabric", "beta"),
            version("3", "1.21.1", "Fabric", "release"),
            version("2", "1.21.1", "fabric", "release"),
            version("1", "1.21.1", "fabric", "beta"),
        ];
        assert_eq!(newest_after("2", versions()).as_deref(), Some("3"));
        assert_eq!(newest_after("1", versions()).as_deref(), Some("4"), "on a beta already");
        assert_eq!(newest_after("3", versions()), None);
        assert_eq!(newest_after("gone", versions()), None);
    }

    #[test]
    fn finds_newer_loader_builds() {
        let builds = ["21.1.180-beta", "21.1.172", "21.1.90"].map(String::from);
        assert_eq!(newer_build(&builds, "21.1.90").as_deref(), Some("21.1.172"));
        assert_eq!(newer_build(&builds, "21.1.172"), None);
        assert_eq!(newer_build(&builds, "21.1.175"), None, "never an older one");
        assert_eq!(newer_build(&builds, "21.1.100-beta").as_deref(), Some("21.1.180-beta"));
        assert_eq!(newer_build(&["1.0.5".into()], "1.0.5-beta").as_deref(), Some("1.0.5"));
        assert_eq!(newer_build(&[], "1"), None);
    }

    #[tokio::test]
    async fn announces_each_version_once_even_after_a_restart() {
        let (state, dir) = crate::instance::tests::server("update-check", "");
        let update = |to: &str| AvailableUpdate { kind: Kind::Mod, name: "Lithium".into(), from: "1".into(), to: to.into() };
        let mut events = state.log_tx.subscribe();
        let mut announced = || std::iter::from_fn(|| events.try_recv().ok())
            .filter_map(|e| if let WsEvent::UpdatesFound { updates, .. } = e { Some(updates) } else { None })
            .collect::<Vec<_>>();

        store(&state, "a", vec![update("2")]).await.unwrap();
        assert_eq!(announced(), [vec![update("2")]]);
        assert!(due(&state, chrono::Utc::now().timestamp()).await.is_empty());

        // As after a restart: only the file is left
        state.instances.write().await.get_mut("a").unwrap().available_updates.clear();
        show_saved(&state, &mut HashSet::new()).await;
        assert_eq!(state.instances.read().await["a"].available_updates, [update("2")]);
        store(&state, "a", vec![update("2")]).await.unwrap();
        assert!(announced().is_empty());

        store(&state, "a", vec![update("3")]).await.unwrap();
        assert_eq!(announced(), [vec![update("3")]]);
        assert_eq!(due(&state, chrono::Utc::now().timestamp() + CHECK_INTERVAL_SECS).await, ["a"]);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
