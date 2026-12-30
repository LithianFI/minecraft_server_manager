//! Compares two releases of a modpack with what's installed, so an update brings the server to
//! the new release without undoing the owner's own changes. Works the same for Modrinth and FTB.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures_util::StreamExt;
use serde::Serialize;
use sha2::{Digest, Sha512};

use crate::mod_mgr::{ModEntry, ModLock, DISABLED_SUFFIX};
use crate::modpack::safe_pack_path;
use crate::state::AppState;
use crate::update::UpdateJob;

const PARALLEL_DOWNLOADS: usize = 6;
/// Log the download progress about this often, in files
const PROGRESS_STEP: usize = 25;
/// Added to the name of an edited file that the pack replaced
const REPLACED_SUFFIX: &str = ".msm-old";
/// Settings and player data that belong to this server, whatever the pack ships
const SERVER_OWN_FILES: &[&str] = &[
    "server.properties", "eula.txt", "user_jvm_args.txt", "ops.json", "whitelist.json",
    "banned-players.json", "banned-ips.json", "usercache.json", "server-icon.png",
];
/// Folders in the world that hold pack content rather than the world itself
const PACK_WORLD_DIRS: &[&str] = &["datapacks", "serverconfig"];

// ── Releases ──────────────────────────────────────────────────────────────────

/// The server side of one modpack version.
pub struct Release {
    pub pack_name: String,
    pub version_name: String,
    pub minecraft: String,
    pub loader: Option<String>,
    pub loader_version: Option<String>,
    /// By path relative to the server folder
    pub files: BTreeMap<String, ReleaseFile>,
    /// The .mrpack that `Origin::Archive` entries are read from
    pub archive: Option<PathBuf>,
}

#[derive(Clone)]
pub struct ReleaseFile {
    pub sha512: Option<String>,
    /// Set for mods that Modrinth knows
    pub project_id: Option<String>,
    pub origin: Origin,
}

#[derive(Clone, PartialEq)]
pub enum Origin {
    Url(String),
    Archive(String),
    /// FTB lists empty files with the address of something else
    Empty,
}

impl ReleaseFile {
    fn is_same_as(&self, other: &ReleaseFile) -> bool {
        match (&self.sha512, &other.sha512) {
            (Some(a), Some(b)) => a == b,
            _ => self.origin == other.origin,
        }
    }
}

/// Fills in the Modrinth project of mods the pack itself doesn't identify.
pub async fn identify_mods(client: &reqwest::Client, releases: &mut [&mut Release]) -> Result<(), String> {
    let hashes: HashSet<String> = releases
        .iter()
        .flat_map(|r| r.files.iter())
        .filter(|(path, f)| is_mod(path) && f.project_id.is_none())
        .filter_map(|(_, f)| f.sha512.clone())
        .collect();
    let projects = crate::mod_mgr::projects_by_hash(client, &hashes.into_iter().collect::<Vec<_>>()).await?;
    for file in releases.iter_mut().flat_map(|r| r.files.values_mut()).filter(|f| f.project_id.is_none()) {
        file.project_id = file.sha512.as_ref().and_then(|h| projects.get(h)).cloned();
    }
    Ok(())
}

// ── Comparing ─────────────────────────────────────────────────────────────────

#[derive(Debug, Serialize, PartialEq)]
pub struct ModChange {
    pub name: String,
    pub from: String,
    pub to: String,
}

/// What an update does. The lists are shown before updating; the private part carries it out.
#[derive(Debug, Default, Serialize)]
pub struct PackPlan {
    pub added: Vec<String>,
    pub updated: Vec<ModChange>,
    pub removed: Vec<String>,
    /// Mods whose version the owner had changed, or had added before the pack did
    pub replaced_yours: Vec<ModChange>,
    pub stays_disabled: Vec<String>,
    pub stays_removed: Vec<String>,
    /// Edited files that the pack changed too: the pack's version is used, the edited one kept aside
    pub conflicts: Vec<String>,
    /// How many other files (configs, scripts, …) change
    pub other_files: usize,
    #[serde(skip)]
    writes: Vec<PlannedWrite>,
    #[serde(skip)]
    deletes: Vec<String>,
}

#[derive(Debug, PartialEq)]
struct PlannedWrite {
    /// Path in the new release
    source: String,
    /// Path on the server; differs for a disabled mod
    target: String,
}

fn is_mod(path: &str) -> bool {
    path.strip_prefix("mods/").is_some_and(|name| !name.contains('/') && name.ends_with(".jar"))
}

fn file_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// A mod's file name without versions: "create-1.21.1-6.0.4.jar" → "create". Only used for mods
/// Modrinth doesn't know.
fn name_without_version(file: &str) -> String {
    let stem = file.trim_end_matches(DISABLED_SUFFIX).trim_end_matches(".jar").to_lowercase();
    let is_version = |part: &str| {
        let part = part.strip_prefix("mc").or_else(|| part.strip_prefix('v')).unwrap_or(part);
        part.starts_with(|c: char| c.is_ascii_digit())
    };
    let is_noise = |part: &str| matches!(part, "" | "neoforge" | "forge" | "fabric" | "mc" | "release" | "beta" | "alpha");
    let parts: Vec<&str> = stem.split(['-', '_', '+', ' ', '[', ']', '(', ')']).filter(|p| !is_version(p) && !is_noise(p)).collect();
    if parts.is_empty() { stem } else { parts.join("-") }
}

/// What makes two files the same mod: its Modrinth project or else its name, unless a release
/// ships several files with that identity.
struct Identities {
    ambiguous: HashSet<String>,
}

impl Identities {
    fn new(releases: [&Release; 2]) -> Self {
        let mut ambiguous = HashSet::new();
        for release in releases {
            let mut seen = HashSet::new();
            for (path, file) in release.files.iter().filter(|(p, _)| is_mod(p)) {
                let id = Self::raw(path, file.project_id.as_deref());
                if !seen.insert(id.clone()) {
                    ambiguous.insert(id);
                }
            }
        }
        Identities { ambiguous }
    }

    fn raw(path: &str, project_id: Option<&str>) -> String {
        match project_id.filter(|p| !p.is_empty()) {
            Some(project) => format!("project:{}", project),
            None => format!("name:{}", name_without_version(file_name(path))),
        }
    }

    fn of(&self, path: &str, project_id: Option<&str>) -> String {
        let id = Self::raw(path, project_id);
        if self.ambiguous.contains(&id) {
            format!("file:{}", file_name(path).trim_end_matches(DISABLED_SUFFIX))
        } else {
            id
        }
    }

    fn mods<'a>(&self, release: &'a Release) -> ModsById<'a> {
        release.files.iter()
            .filter(|(path, _)| is_mod(path))
            .map(|(path, file)| (self.of(path, file.project_id.as_deref()), (path, file)))
            .collect()
    }
}

type ModsById<'a> = HashMap<String, (&'a String, &'a ReleaseFile)>;

/// Modrinth may know only one of a mod's two versions, so the two get different identities.
/// Gives new mods without a counterpart the identity of the leftover old one with the same name.
fn pair_by_name<'a>(old: &ModsById, new: ModsById<'a>) -> ModsById<'a> {
    let name_of = |path: &str| name_without_version(file_name(path));
    let mut leftovers: HashMap<String, Vec<&String>> = HashMap::new();
    for (id, (path, _)) in old.iter().filter(|(id, _)| !new.contains_key(*id)) {
        leftovers.entry(name_of(path)).or_default().push(id);
    }
    let mut unmatched: HashMap<String, usize> = HashMap::new();
    for (_, (path, _)) in new.iter().filter(|(id, _)| !old.contains_key(*id)) {
        *unmatched.entry(name_of(path)).or_default() += 1;
    }
    new.into_iter()
        .map(|(id, (path, file))| {
            let name = name_of(path);
            match leftovers.get(&name).map(Vec::as_slice) {
                Some([old_id]) if !old.contains_key(&id) && unmatched[&name] == 1 => (old_id.to_string(), (path, file)),
                _ => (id, (path, file)),
            }
        })
        .collect()
}

/// Compares the installed release, the new one and the server. `lock` must be up to date.
/// Blocking: hashes the files that the pack changed.
pub fn plan(old: &Release, new: &Release, lock: &ModLock, server: &Path) -> PackPlan {
    let mut plan = PackPlan::default();
    plan_mods(&mut plan, old, new, lock);
    plan_other_files(&mut plan, old, new, server);
    plan
}

fn plan_mods(plan: &mut PackPlan, old: &Release, new: &Release, lock: &ModLock) {
    let identities = Identities::new([old, new]);
    let old_mods = identities.mods(old);
    let new_mods = pair_by_name(&old_mods, identities.mods(new));

    // Which pack mod each installed jar is: by file name if it's exactly the pack's, else by identity
    let mut by_file: HashMap<&str, &String> = HashMap::new();
    for (id, (path, _)) in old_mods.iter().chain(&new_mods) {
        by_file.insert(file_name(path), id);
    }
    let mut installed: HashMap<String, Vec<&ModEntry>> = HashMap::new();
    for entry in &lock.mods {
        let file = entry.filename.trim_end_matches(DISABLED_SUFFIX);
        let id = match by_file.get(file) {
            Some(id) => id.to_string(),
            None => identities.of(file, Some(&entry.modrinth_project_id)),
        };
        installed.entry(id).or_default().push(entry);
    }

    for (id, (path, file)) in &new_mods {
        let shipped_before = old_mods.get(id);
        let entries = installed.get(id).map(Vec::as_slice).unwrap_or_default();
        let Some(current) = entries.first() else {
            if shipped_before.is_some() {
                plan.stays_removed.push(display_name(path));
            } else {
                plan.added.push(display_name(path));
                plan.writes.push(PlannedWrite { source: path.to_string(), target: path.to_string() });
            }
            continue;
        };

        let is_disabled = entries.iter().all(|e| e.disabled);
        if is_disabled {
            plan.stays_disabled.push(current.name.clone());
        }
        // Already there, whatever it is called
        let up_to_date = entries.iter().find(|e| file.sha512.as_ref() == Some(&e.sha512));
        let target = match up_to_date {
            Some(entry) => format!("mods/{}", entry.filename),
            None => format!("{}{}", path, if is_disabled { DISABLED_SUFFIX } else { "" }),
        };
        let extra = entries.iter().map(|e| format!("mods/{}", e.filename)).filter(|p| *p != target);
        plan.deletes.extend(extra);
        if up_to_date.is_some() {
            continue;
        }
        plan.writes.push(PlannedWrite { source: path.to_string(), target });
        let change = ModChange {
            name: current.name.clone(),
            from: current.filename.trim_end_matches(DISABLED_SUFFIX).to_string(),
            to: file_name(path).to_string(),
        };
        let is_packs_own = shipped_before.is_some_and(|(_, f)| f.sha512.as_ref() == Some(&current.sha512));
        if is_packs_own { plan.updated.push(change) } else { plan.replaced_yours.push(change) }
    }

    for id in old_mods.keys().filter(|id| !new_mods.contains_key(*id)) {
        for entry in installed.get(id).into_iter().flatten() {
            plan.removed.push(entry.name.clone());
            plan.deletes.push(format!("mods/{}", entry.filename));
        }
    }

    for names in [&mut plan.added, &mut plan.removed, &mut plan.stays_disabled, &mut plan.stays_removed] {
        names.sort_by_key(|n| n.to_lowercase());
    }
    for changes in [&mut plan.updated, &mut plan.replaced_yours] {
        changes.sort_by_key(|c| c.name.to_lowercase());
    }
}

fn plan_other_files(plan: &mut PackPlan, old: &Release, new: &Release, server: &Path) {
    let level = crate::datapack_mgr::read_level_name(server).unwrap_or_else(|| "world".to_string());

    for (path, file) in new.files.iter().filter(|(p, _)| !is_mod(p)) {
        let before = old.files.get(path);
        // Not changed by the pack: any difference is the owner's
        if before.is_some_and(|b| b.is_same_as(file)) {
            continue;
        }
        let on_server = server.join(path);
        if on_server.exists() {
            let current = hash_file(&on_server);
            if is_servers_own(path, &level) || (current.is_some() && current == file.sha512) {
                continue;
            }
            let is_unedited = current.is_some() && before.is_some_and(|b| b.sha512 == current);
            if !is_unedited {
                plan.conflicts.push(path.clone());
            }
        }
        plan.other_files += 1;
        plan.writes.push(PlannedWrite { source: path.clone(), target: path.clone() });
    }

    // Leftovers of the old release, such as scripts for mods that are gone. Edited ones stay.
    for (path, file) in old.files.iter().filter(|(p, _)| !is_mod(p) && !new.files.contains_key(*p)) {
        if !is_servers_own(path, &level) && file.sha512.is_some() && hash_file(&server.join(path)) == file.sha512 {
            plan.other_files += 1;
            plan.deletes.push(path.clone());
        }
    }
}

/// Files an update never replaces or deletes: this server's settings, players and world.
fn is_servers_own(path: &str, level: &str) -> bool {
    if SERVER_OWN_FILES.contains(&path) {
        return true;
    }
    path.strip_prefix(level)
        .and_then(|rest| rest.strip_prefix('/'))
        .is_some_and(|in_world| !PACK_WORLD_DIRS.contains(&in_world.split('/').next().unwrap_or_default()))
}

fn display_name(path: &str) -> String {
    file_name(path).trim_end_matches(".jar").to_string()
}

pub fn hash_file(path: &Path) -> Option<String> {
    let mut file = std::fs::File::open(path).ok()?;
    let mut hasher = Sha512::new();
    std::io::copy(&mut file, &mut hasher).ok()?;
    Some(hex::encode(hasher.finalize()))
}

// ── Carrying it out ───────────────────────────────────────────────────────────

/// An update whose files are all downloaded to `staging`.
pub struct StagedUpdate {
    pub old: Release,
    pub new: Release,
    staging: PathBuf,
    staged: HashSet<String>,
}

impl Drop for StagedUpdate {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.staging);
    }
}

/// Downloads every file the plan writes and checks its hash, without touching the server.
pub async fn stage(state: &AppState, plan: &PackPlan, old: Release, new: Release, staging: PathBuf, job: &UpdateJob) -> Result<StagedUpdate, String> {
    let _ = std::fs::remove_dir_all(&staging);
    // Created first, so the folder is cleaned up however this ends
    let mut update = StagedUpdate { old, new, staging, staged: HashSet::new() };
    let total = plan.writes.len();
    job.log(format!("Downloading {} file{}…", total, if total == 1 { "" } else { "s" }));

    let new = &update.new;
    let staging = &update.staging;
    let mut from_archive = Vec::new();
    let mut downloads = Vec::new();
    for write in &plan.writes {
        let file = &new.files[&write.source];
        match &file.origin {
            Origin::Archive(entry) => from_archive.push((entry.clone(), safe_pack_path(staging, &write.source)?)),
            _ => downloads.push(download(state.http_client.clone(), safe_pack_path(staging, &write.source)?, write.source.clone(), file.clone())),
        }
    }

    let mut done = 0;
    let mut results = futures_util::stream::iter(downloads).buffer_unordered(PARALLEL_DOWNLOADS);
    while let Some(result) = results.next().await {
        result?;
        done += 1;
        if done % PROGRESS_STEP == 0 {
            job.log(format!("{} of {} files…", done, total));
        }
    }
    drop(results);

    if let Some(archive) = new.archive.clone().filter(|_| !from_archive.is_empty()) {
        tokio::task::spawn_blocking(move || extract(&archive, &from_archive))
            .await
            .map_err(|e| format!("Extracting the modpack failed: {}", e))??;
    }
    update.staged = plan.writes.iter().map(|w| w.source.clone()).collect();
    Ok(update)
}

async fn download(client: reqwest::Client, dest: PathBuf, path: String, file: ReleaseFile) -> Result<(), String> {
    let bytes = match &file.origin {
        Origin::Url(url) => client
            .get(url)
            .header("User-Agent", "msm/0.1")
            .send().await
            .and_then(|r| r.error_for_status())
            .map_err(|e| format!("Failed to download {}: {}", path, e))?
            .bytes().await
            .map_err(|e| format!("Failed to read {}: {}", path, e))?
            .to_vec(),
        _ => Vec::new(),
    };
    if file.sha512.as_ref().is_some_and(|expected| hex::encode(Sha512::digest(&bytes)) != expected.to_lowercase()) {
        return Err(format!("{} arrived damaged (its hash doesn't match)", path));
    }
    write_file(&dest, &bytes)
}

fn write_file(dest: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("Failed to create {}: {}", parent.display(), e))?;
    }
    std::fs::write(dest, bytes).map_err(|e| format!("Failed to write {}: {}", dest.display(), e))
}

fn extract(archive: &Path, entries: &[(String, PathBuf)]) -> Result<(), String> {
    let file = std::fs::File::open(archive).map_err(|e| format!("Failed to open the modpack: {}", e))?;
    let mut zip = zip::ZipArchive::new(file).map_err(|e| format!("Failed to open the modpack: {}", e))?;
    for (name, dest) in entries {
        let mut entry = zip.by_name(name).map_err(|e| format!("Failed to read {}: {}", name, e))?;
        let mut bytes = Vec::new();
        std::io::Read::read_to_end(&mut entry, &mut bytes).map_err(|e| format!("Failed to read {}: {}", name, e))?;
        write_file(dest, &bytes)?;
    }
    Ok(())
}

impl StagedUpdate {
    /// Applies the update. The plan is made again, because mods can have been switched on or off
    /// while it was downloading. Blocking.
    pub fn apply(&self, lock: &ModLock, server: &Path) -> Result<PackPlan, String> {
        let plan = plan(&self.old, &self.new, lock, server);
        if let Some(write) = plan.writes.iter().find(|w| !self.staged.contains(&w.source)) {
            return Err(format!("{} changed on the server during the update. Try again.", write.target));
        }
        for path in &plan.deletes {
            match std::fs::remove_file(safe_pack_path(server, path)?) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(format!("Failed to remove {}: {}", path, e)),
            }
        }
        for path in &plan.conflicts {
            let edited = safe_pack_path(server, path)?;
            let mut aside = edited.clone().into_os_string();
            aside.push(REPLACED_SUFFIX);
            std::fs::rename(&edited, &aside).map_err(|e| format!("Failed to keep your {}: {}", path, e))?;
        }
        for write in &plan.writes {
            let target = safe_pack_path(server, &write.target)?;
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent).map_err(|e| format!("Failed to create {}: {}", parent.display(), e))?;
            }
            std::fs::copy(safe_pack_path(&self.staging, &write.source)?, &target)
                .map_err(|e| format!("Failed to write {}: {}", write.target, e))?;
        }
        Ok(plan)
    }
}

pub fn log_plan(plan: &PackPlan, job: &UpdateJob) {
    let changes = |verb: &str, list: &[ModChange]| {
        for c in list {
            job.log(format!("{} {}: {} → {}", verb, c.name, c.from, c.to));
        }
    };
    changes("Updated", &plan.updated);
    changes("⚠ Replaced your version of", &plan.replaced_yours);
    for (verb, names) in [
        ("Added", &plan.added),
        ("Removed", &plan.removed),
        ("Kept disabled:", &plan.stays_disabled),
        ("Left out, because you had removed it:", &plan.stays_removed),
    ] {
        for name in names {
            job.log(format!("{} {}", verb, name));
        }
    }
    for path in &plan.conflicts {
        job.log(format!("⚠ {} was changed by both you and the pack: the pack's is used, yours is now {}{}", path, file_name(path), REPLACED_SUFFIX));
    }
    if plan.other_files > 0 {
        job.log(format!("Updated {} config and other files", plan.other_files));
    }
}

/// Reads both releases and compares them with the server.
pub async fn compare(state: &Arc<AppState>, instance_id: &str, old_version: &str, new_version: &str) -> Result<(PackPlan, Release, Release), String> {
    let (server_path, instance_dir, pack, installed_minecraft) = {
        let instances = state.instances.read().await;
        let inst = instances.get(instance_id).ok_or_else(|| format!("Instance '{}' not found", instance_id))?;
        let meta = &inst.config.instance;
        (
            inst.config.server.path.clone(),
            inst.instance_dir.clone(),
            meta.pack().ok_or("MSM doesn't know which modpack this server uses")?,
            meta.minecraft_version.clone(),
        )
    };
    if old_version == new_version {
        return Err("That version is already installed.".to_string());
    }
    let mut old = pack.load_release(state, &instance_dir, old_version).await?;
    let mut new = pack.load_release(state, &instance_dir, new_version).await?;
    if crate::setup::version_key(&new.minecraft) < crate::setup::version_key(&installed_minecraft) {
        return Err(format!(
            "That version is for Minecraft {}, older than the installed {}: worlds can't be downgraded.",
            new.minecraft, installed_minecraft
        ));
    }
    identify_mods(&state.http_client, &mut [&mut old, &mut new]).await?;
    // Rescan so mods added, removed or replaced by hand are seen
    let lock = if server_path.join("mods").is_dir() {
        crate::mod_mgr::scan_mods(&state.http_client, &server_path, &instance_dir).await?
    } else {
        ModLock::default()
    };
    tokio::task::spawn_blocking(move || {
        let plan = plan(&old, &new, &lock, &server_path);
        (plan, old, new)
    })
    .await
    .map_err(|e| format!("Comparing the modpack versions failed: {}", e))
}

/// Modrinth projects of the installed pack's mods. Updating those separately can break the
/// combination the pack's author tested.
pub async fn pack_projects(state: &Arc<AppState>, instance_id: &str) -> Result<HashSet<String>, String> {
    let (instance_dir, pack, version) = {
        let instances = state.instances.read().await;
        let inst = instances.get(instance_id).ok_or_else(|| format!("Instance '{}' not found", instance_id))?;
        let Some(pack) = inst.config.instance.pack() else { return Ok(HashSet::new()) };
        let Some(version) = pack.installed_version() else { return Ok(HashSet::new()) };
        (inst.instance_dir.clone(), pack, version)
    };
    let mut release = pack.load_release(state, &instance_dir, &version).await?;
    identify_mods(&state.http_client, &mut [&mut release]).await?;
    Ok(release.files.into_values().filter_map(|f| f.project_id).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sha(content: &str) -> String {
        hex::encode(Sha512::digest(content))
    }

    /// (path, content, Modrinth project)
    fn release(files: &[(&str, &str, &str)]) -> Release {
        Release {
            pack_name: "Pack".into(), version_name: "1".into(), minecraft: "1.21.1".into(), loader: None, loader_version: None,
            archive: None,
            files: files.iter().map(|(path, content, project)| (path.to_string(), ReleaseFile {
                sha512: Some(sha(content)),
                project_id: Some(project.to_string()).filter(|p| !p.is_empty()),
                origin: Origin::Url(format!("http://pack/{path}/{content}")),
            })).collect(),
        }
    }

    /// (file name, content, Modrinth project)
    fn lock(mods: &[(&str, &str, &str)]) -> ModLock {
        ModLock { mods: mods.iter().map(|(file, content, project)| ModEntry {
            name: file.split('-').next().unwrap().into(),
            modrinth_project_id: project.to_string(),
            modrinth_version_id: String::new(),
            version_number: String::new(),
            filename: file.to_string(),
            sha512: sha(content),
            disabled: file.ends_with(DISABLED_SUFFIX),
        }).collect() }
    }

    fn server(tag: &str, files: &[(&str, &str)]) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("msm-pack-test-{}-{}", tag, std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for (path, content) in files {
            write_file(&dir.join(path), content.as_bytes()).unwrap();
        }
        dir
    }

    fn writes(plan: &PackPlan) -> Vec<&str> {
        let mut out: Vec<&str> = plan.writes.iter().map(|w| w.target.as_str()).collect();
        out.sort();
        out
    }

    fn sorted(mut list: Vec<String>) -> Vec<String> {
        list.sort();
        list
    }

    fn mods_plan(old: &[(&str, &str, &str)], new: &[(&str, &str, &str)], installed: &[(&str, &str, &str)]) -> PackPlan {
        plan(&release(old), &release(new), &lock(installed), Path::new("/nonexistent"))
    }

    #[test]
    fn updates_adds_and_removes_pack_mods() {
        let p = mods_plan(
            &[("mods/a-1.jar", "a1", "A"), ("mods/gone-1.jar", "g1", "G"), ("mods/same-1.jar", "s1", "S")],
            &[("mods/a-2.jar", "a2", "A"), ("mods/new-1.jar", "n1", "N"), ("mods/same-1.jar", "s1", "S")],
            &[("a-1.jar", "a1", "A"), ("gone-1.jar", "g1", "G"), ("same-1.jar", "s1", "S"), ("mine-1.jar", "m1", "M")],
        );
        assert_eq!(writes(&p), ["mods/a-2.jar", "mods/new-1.jar"]);
        assert_eq!(sorted(p.deletes), ["mods/a-1.jar", "mods/gone-1.jar"]);
        assert_eq!((p.updated.len(), p.added, p.removed), (1, vec!["new-1".to_string()], vec!["gone".to_string()]));
        assert!(p.replaced_yours.is_empty() && p.stays_removed.is_empty());
    }

    #[test]
    fn replaces_mods_the_owner_updated_or_added_instead_of_duplicating_them() {
        let p = mods_plan(
            &[("mods/a-1.jar", "a1", "A")],
            &[("mods/a-2.jar", "a2", "A"), ("mods/b-1.jar", "b1", "B")],
            &[("a-1.5.jar", "a1.5", "A"), ("b-0.9.jar", "b0.9", "B")],
        );
        assert_eq!(writes(&p), ["mods/a-2.jar", "mods/b-1.jar"]);
        assert_eq!(p.replaced_yours.len(), 2);
        assert_eq!(sorted(p.deletes), ["mods/a-1.5.jar", "mods/b-0.9.jar"]);
    }

    #[test]
    fn disabled_mods_stay_disabled_and_removed_ones_removed() {
        let p = mods_plan(
            &[("mods/a-1.jar", "a1", "A"), ("mods/b-1.jar", "b1", "B"), ("mods/c-1.jar", "c1", "C")],
            &[("mods/a-2.jar", "a2", "A"), ("mods/b-2.jar", "b2", "B"), ("mods/c-1.jar", "c1", "C")],
            &[("a-1.jar.disabled", "a1", "A"), ("c-1.jar.disabled", "c1", "C")],
        );
        assert_eq!(writes(&p), ["mods/a-2.jar.disabled"]);
        assert_eq!(p.deletes, ["mods/a-1.jar.disabled"]);
        assert_eq!(p.stays_disabled, ["a", "c"]);
        assert_eq!(p.stays_removed, ["b-2"]);
    }

    #[test]
    fn matches_mods_unknown_to_modrinth_by_name() {
        let p = mods_plan(
            &[("mods/ftb-quests-neoforge-2101.1.1.jar", "q1", ""), ("mods/off_1.21.1-3.jar", "o1", "")],
            &[("mods/ftb-quests-neoforge-2101.1.9.jar", "q2", ""), ("mods/off_1.21.1-4.jar", "o2", "")],
            &[("ftb-quests-neoforge-2101.1.1.jar", "q1", ""), ("off_1.21.1-3.jar.disabled", "o1", "")],
        );
        assert_eq!(writes(&p), ["mods/ftb-quests-neoforge-2101.1.9.jar", "mods/off_1.21.1-4.jar.disabled"]);
        assert_eq!(p.deletes.len(), 2);
    }

    #[test]
    fn matches_mods_that_modrinth_knows_in_one_version_only() {
        let p = mods_plan(
            &[("mods/Ding-1.18-1.3.0.jar", "d1", "")],
            &[("mods/Ding-1.18.2-Forge-1.4.0.jar", "d2", "D")],
            &[("Ding-1.18-1.3.0.jar.disabled", "d1", "")],
        );
        assert_eq!(writes(&p), ["mods/Ding-1.18.2-Forge-1.4.0.jar.disabled"]);
        assert!(p.added.is_empty() && p.removed.is_empty());
    }

    #[test]
    fn several_files_of_one_project_are_told_apart_by_name() {
        let p = mods_plan(
            &[("mods/core-1.jar", "c1", "P"), ("mods/extra-1.jar", "e1", "P")],
            &[("mods/core-2.jar", "c2", "P"), ("mods/extra-1.jar", "e1", "P")],
            &[("core-1.jar", "c1", "P"), ("extra-1.jar", "e1", "P")],
        );
        assert_eq!(writes(&p), ["mods/core-2.jar"]);
        assert_eq!(p.deletes, ["mods/core-1.jar"]);
    }

    #[test]
    fn keeps_edited_configs_and_this_servers_own_files() {
        let old = release(&[
            ("config/plain.toml", "1", ""), ("config/edited.toml", "1", ""), ("config/both.toml", "1", ""),
            ("config/dropped.toml", "1", ""), ("config/dropped-edited.toml", "1", ""),
            ("server.properties", "1", ""), ("world/level.dat", "1", ""), ("world/datapacks/p.zip", "1", ""),
        ]);
        let new = release(&[
            ("config/plain.toml", "2", ""), ("config/edited.toml", "1", ""), ("config/both.toml", "2", ""),
            ("config/new.toml", "2", ""), ("config/mine.toml", "2", ""),
            ("server.properties", "2", ""), ("world/level.dat", "2", ""), ("world/datapacks/p.zip", "2", ""),
        ]);
        let dir = server("configs", &[
            ("config/plain.toml", "1"), ("config/edited.toml", "mine"), ("config/both.toml", "mine"),
            ("config/dropped.toml", "1"), ("config/dropped-edited.toml", "mine"), ("config/mine.toml", "mine"),
            ("server.properties", "mine"), ("world/level.dat", "played"), ("world/datapacks/p.zip", "1"),
        ]);
        let staging = server("configs-staging", &[
            ("config/plain.toml", "2"), ("config/both.toml", "2"), ("config/new.toml", "2"), ("config/mine.toml", "2"), ("world/datapacks/p.zip", "2"),
        ]);
        let p = plan(&old, &new, &ModLock::default(), &dir);
        assert_eq!(p.conflicts, ["config/both.toml", "config/mine.toml"]);
        let staged = p.writes.iter().map(|w| w.source.clone()).collect();
        StagedUpdate { old, new, staging: staging.clone(), staged }.apply(&ModLock::default(), &dir).unwrap();

        let read = |p: &str| std::fs::read_to_string(dir.join(p)).unwrap_or_else(|_| "-".into());
        for (path, expected) in [
            ("config/plain.toml", "2"), ("config/edited.toml", "mine"), ("config/new.toml", "2"),
            ("config/both.toml", "2"), ("config/both.toml.msm-old", "mine"), ("config/mine.toml.msm-old", "mine"),
            ("config/dropped.toml", "-"), ("config/dropped-edited.toml", "mine"),
            ("server.properties", "mine"), ("world/level.dat", "played"), ("world/datapacks/p.zip", "2"),
        ] {
            assert_eq!(read(path), expected, "{path}");
        }
        assert!(!staging.exists(), "downloads are cleaned up");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn refuses_to_apply_what_was_not_downloaded() {
        let dir = server("unstaged", &[]);
        let update = StagedUpdate {
            old: release(&[]), new: release(&[("mods/a-1.jar", "a", "A")]), staging: dir.join("staging"), staged: HashSet::new(),
        };
        assert!(update.apply(&ModLock::default(), &dir).is_err());
        assert!(!dir.join("mods").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn strips_versions_from_file_names() {
        for (file, name) in [
            ("create-1.21.1-6.0.4.jar", "create"), ("ftb-quests-neoforge-2101.1.1.jar", "ftb-quests"),
            ("Jade-1.21-NeoForge-15.0.jar.disabled", "jade"), ("appliedenergistics2-19.0.1.jar", "appliedenergistics2"),
            ("lib_mc1.21_v3.jar", "lib"), ("1.2.jar", "1.2"),
        ] {
            assert_eq!(name_without_version(file), name);
        }
    }
}
