//! Copies backups to Proton Drive, in `MSM backups/<server>/`: verified ones automatically, and any
//! complete one when the user asks. A server that isn't in use can't get a verified backup.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex, MutexGuard, Notify, RwLock};

use crate::backup::{self, BackupInfo};
use crate::config::BackupConfig;
use crate::proton::{self, CliError, Node, ProtonCli};
use crate::restore_new::{self, Upload};
use crate::state::{AppState, InstanceInfo, WsEvent};
use crate::verify::{self, Health};
use crate::{auth, disk};

const FOLDER: &str = "MSM backups";
const ARCHIVE_SUFFIX: &str = ".tar.zst";
const CHECK_EVERY: Duration = Duration::from_secs(60);
/// Pauses before trying a failed upload again; after these it's given up
const RETRY_AFTER: [Duration; 2] = [Duration::from_secs(600), Duration::from_secs(3600)];
const BUSY: &str = "Proton Drive is busy with a backup. Try again when that has finished.";

/// A backup in the cloud that MSM uploaded.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Uploaded {
    pub filename: String,
    pub size_bytes: u64,
    /// When the backup was made
    pub created_at: i64,
    /// The user asked for it, so it may be unverified. Never counted together with automatic ones.
    #[serde(default)]
    pub is_requested: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum Login {
    #[default]
    SignedOut,
    /// Waiting for the user to sign in at `url`, once that's known
    Waiting { url: Option<String> },
    SignedIn,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct Job {
    instance_id: String,
    filename: String,
    /// The user asked for it, rather than the backup settings
    is_requested: bool,
}

/// What is being done for a server's cloud backup.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Activity {
    BackingUp,
    Queued,
    Uploading,
}

struct Failure {
    attempts: usize,
    at: Instant,
    error: String,
}

pub struct Cloud {
    cli: ProtonCli,
    /// The CLI rewrites its stored login, so only one runs at a time
    in_use: Mutex<()>,
    login: RwLock<Login>,
    login_task: Mutex<Option<tokio::task::AbortHandle>>,
    /// Why the last login failed or ended
    login_error: RwLock<Option<String>>,
    uploading: RwLock<Option<Job>>,
    /// Servers being backed up for an upload the user asked for
    backing_up: Mutex<HashSet<String>>,
    /// Uploads the user asked for
    requested: Mutex<VecDeque<Job>>,
    failures: Mutex<HashMap<Job, Failure>>,
    /// Backups MSM uploaded, per instance. Only these are ever deleted from the cloud.
    uploads: Mutex<BTreeMap<String, Vec<Uploaded>>>,
    /// Makes the uploader look for work now
    pub wake: Notify,
}

impl Cloud {
    pub fn new(cli: ProtonCli) -> Self {
        let uploads = read_uploads(&cli.home().join("uploads.json"));
        let login = if signed_in_marker(&cli).exists() { Login::SignedIn } else { Login::SignedOut };
        Cloud {
            cli,
            in_use: Default::default(),
            backing_up: Default::default(),
            login: RwLock::new(login),
            login_task: Default::default(),
            login_error: Default::default(),
            uploading: Default::default(),
            requested: Default::default(),
            failures: Default::default(),
            uploads: Mutex::new(uploads),
            wake: Notify::new(),
        }
    }

    pub async fn mark_uploaded(&self, instance_id: &str, mut backups: Vec<BackupInfo>) -> Vec<BackupInfo> {
        let uploads = self.uploads.lock().await;
        let known = uploads.get(instance_id).map(Vec::as_slice).unwrap_or_default();
        for backup in &mut backups {
            backup.is_uploaded = known.iter().any(|u| u.filename == backup.filename);
        }
        backups
    }

    fn try_use(&self) -> Result<MutexGuard<'_, ()>, String> {
        self.in_use.try_lock().map_err(|_| BUSY.to_string())
    }

    /// Applies a change to the list of uploads and saves it.
    async fn change_uploads(&self, instance_id: &str, change: impl FnOnce(&mut Vec<Uploaded>)) -> Result<(), String> {
        let mut uploads = self.uploads.lock().await;
        change(uploads.entry(instance_id.to_string()).or_default());
        let path = self.cli.home().join("uploads.json");
        let partial = path.with_extension("partial");
        serde_json::to_vec_pretty(&*uploads)
            .map_err(|e| e.to_string())
            .and_then(|json| std::fs::write(&partial, json).and_then(|_| std::fs::rename(&partial, &path)).map_err(|e| e.to_string()))
            .map_err(|e| format!("Couldn't save the list of uploads: {}", e))
    }
}

fn signed_in_marker(cli: &ProtonCli) -> PathBuf {
    cli.home().join("signed-in")
}

fn read_uploads(path: &Path) -> BTreeMap<String, Vec<Uploaded>> {
    let Ok(text) = std::fs::read_to_string(path) else { return Default::default() };
    serde_json::from_str(&text).unwrap_or_else(|e| {
        tracing::warn!("{}: {}. Backups already in the cloud won't be cleaned up.", path.display(), e);
        Default::default()
    })
}

// ── Login ─────────────────────────────────────────────────────────────────────

/// The login opens the user's whole Proton Drive, so the dashboard must not be open to everyone.
fn ensure_allowed(state: &AppState) -> Result<(), String> {
    if !auth::has_password(state) {
        return Err("Set a dashboard password first: the login gives access to your whole Proton Drive.".to_string());
    }
    if !state.cloud.cli.is_installed() {
        return Err("Proton's Drive CLI, gpg and pass must be installed. MSM's Docker image has them.".to_string());
    }
    Ok(())
}

async fn ensure_signed_in(state: &AppState) -> Result<(), String> {
    ensure_allowed(state)?;
    match *state.cloud.login.read().await {
        Login::SignedIn => Ok(()),
        _ => Err("Connect Proton Drive first.".to_string()),
    }
}

async fn set_login(state: &AppState, login: Login, error: Option<String>) {
    let marker = signed_in_marker(&state.cloud.cli);
    let saved = match login {
        Login::SignedIn => std::fs::write(&marker, ""),
        _ if marker.exists() => std::fs::remove_file(&marker),
        _ => Ok(()),
    };
    if let Err(e) = saved {
        tracing::warn!("{}: {}", marker.display(), e);
    }
    *state.cloud.login_error.write().await = error;
    *state.cloud.login.write().await = login;
    let _ = state.log_tx.send(WsEvent::CloudChanged);
}

/// Starts signing in; the address to open follows in the status.
pub async fn start_login(state: &Arc<AppState>) -> Result<(), String> {
    ensure_allowed(state)?;
    let mut task = state.cloud.login_task.lock().await;
    if *state.cloud.login.read().await != Login::SignedOut {
        return Err("Proton Drive is already connected or being connected.".to_string());
    }
    set_login(state, Login::Waiting { url: None }, None).await;
    let state = state.clone();
    let handle = tokio::spawn(async move {
        let _in_use = state.cloud.in_use.lock().await;
        let shared = state.clone();
        let show_url = move |url| {
            tokio::spawn(async move {
                // Unless it was cancelled in the meantime
                if let Login::Waiting { url: shown } = &mut *shared.cloud.login.write().await {
                    *shown = Some(url);
                }
                let _ = shared.log_tx.send(WsEvent::CloudChanged);
            });
        };
        match state.cloud.cli.login(show_url).await {
            Ok(()) => {
                tracing::info!("Connected to Proton Drive");
                state.cloud.failures.lock().await.clear();
                set_login(&state, Login::SignedIn, None).await;
                state.cloud.wake.notify_one();
            }
            Err(e) => set_login(&state, Login::SignedOut, Some(e.to_string())).await,
        }
    });
    *task = Some(handle.abort_handle());
    Ok(())
}

pub async fn cancel_login(state: &AppState) {
    let task = state.cloud.login_task.lock().await.take();
    if matches!(*state.cloud.login.read().await, Login::Waiting { .. }) {
        if let Some(task) = task {
            task.abort();
        }
    } else {
        return;
    }
    set_login(state, Login::SignedOut, None).await;
}

/// Signs out. The uploaded backups stay in the cloud.
pub async fn logout(state: &AppState) -> Result<(), String> {
    ensure_allowed(state)?;
    let _in_use = state.cloud.try_use()?;
    match state.cloud.cli.logout().await {
        Ok(()) | Err(CliError::SignedOut) => {}
        Err(e) => return Err(format!("Couldn't sign out: {}", e)),
    }
    state.cloud.requested.lock().await.clear();
    set_login(state, Login::SignedOut, None).await;
    Ok(())
}

// ── Status ────────────────────────────────────────────────────────────────────

#[derive(Serialize)]
pub struct Status {
    pub is_installed: bool,
    pub has_password: bool,
    pub login: Login,
    pub error: Option<String>,
    pub servers: Vec<ServerStatus>,
}

#[derive(Serialize)]
pub struct ServerStatus {
    pub instance_id: String,
    pub display_name: String,
    pub is_enabled: bool,
    pub newest: Option<Uploaded>,
    pub activity: Option<Activity>,
    /// Why the newest upload hasn't worked
    pub error: Option<String>,
}

pub async fn status(state: &AppState) -> Status {
    let cloud = &state.cloud;
    let uploads = cloud.uploads.lock().await.clone();
    let errors: HashMap<String, String> = cloud.failures.lock().await.iter()
        .map(|(job, f)| (job.instance_id.clone(), f.error.clone()))
        .collect();
    let activities = activities(cloud).await;
    let mut servers: Vec<ServerStatus> = state.instances.read().await.values()
        .map(|i| ServerStatus {
            instance_id: i.id.clone(),
            display_name: InstanceInfo::from(i).display_name,
            is_enabled: i.config.backup.as_ref().is_some_and(|b| b.cloud),
            newest: uploads.get(&i.id).and_then(|u| u.iter().max_by_key(|u| u.created_at)).cloned(),
            activity: activities.get(&i.id).copied(),
            error: errors.get(&i.id).cloned(),
        })
        .collect();
    servers.sort_by(|a, b| a.display_name.cmp(&b.display_name));
    Status {
        is_installed: cloud.cli.is_installed(),
        has_password: auth::has_password(state),
        login: cloud.login.read().await.clone(),
        error: cloud.login_error.read().await.clone(),
        servers,
    }
}

async fn activities(cloud: &Cloud) -> HashMap<String, Activity> {
    let mut found: HashMap<String, Activity> = HashMap::new();
    found.extend(cloud.requested.lock().await.iter().map(|job| (job.instance_id.clone(), Activity::Queued)));
    found.extend(cloud.uploading.read().await.iter().map(|job| (job.instance_id.clone(), Activity::Uploading)));
    found.extend(cloud.backing_up.lock().await.iter().map(|id| (id.clone(), Activity::BackingUp)));
    found
}

// ── Uploads ───────────────────────────────────────────────────────────────────

/// Starts making a backup that is uploaded whether or not it can be verified.
pub async fn start_backup(state: &Arc<AppState>, instance_id: String) -> Result<(), String> {
    ensure_signed_in(state).await?;
    if !state.instances.read().await.contains_key(&instance_id) {
        return Err(format!("Instance '{}' not found", instance_id));
    }
    if !state.cloud.backing_up.lock().await.insert(instance_id.clone()) {
        return Err("A cloud backup of this server is already being made.".to_string());
    }
    let _ = state.log_tx.send(WsEvent::CloudChanged);
    tokio::spawn(back_up_and_upload(state.clone(), instance_id));
    Ok(())
}

async fn back_up_and_upload(state: Arc<AppState>, instance_id: String) {
    let made = backup::create_and_report(&state, &instance_id, false).await;
    if let Some((info, _)) = &made
        && let Err(e) = queue(&state, &instance_id, &info.filename).await
    {
        warn(&state, &instance_id, &format!("{} couldn't be uploaded to Proton Drive: {}", info.filename, e));
    }
    state.cloud.backing_up.lock().await.remove(&instance_id);
    let _ = state.log_tx.send(WsEvent::CloudChanged);
    // A running server is watched for a while, which the upload doesn't wait for
    if let Some((info, run_id)) = made {
        verify::check_backup(&state, &instance_id, &info, run_id, &verify::LIMITS).await;
    }
}

/// Queues a backup the user picked.
pub async fn request_upload(state: &AppState, instance_id: &str, filename: &str) -> Result<(), String> {
    ensure_signed_in(state).await?;
    queue(state, instance_id, filename).await
}

async fn queue(state: &AppState, instance_id: &str, filename: &str) -> Result<(), String> {
    backup::backup_path(instance_id, filename)?;
    let job = Job { instance_id: instance_id.to_string(), filename: filename.to_string(), is_requested: true };
    state.cloud.failures.lock().await.remove(&job);
    let mut requested = state.cloud.requested.lock().await;
    if !requested.contains(&job) {
        requested.push_back(job);
    }
    drop(requested);
    state.cloud.wake.notify_one();
    let _ = state.log_tx.send(WsEvent::CloudChanged);
    Ok(())
}

pub fn start_uploader(state: Arc<AppState>) {
    tokio::spawn(async move {
        loop {
            while let Some(job) = next_job(&state).await {
                run_job(&state, job).await;
            }
            let _ = tokio::time::timeout(CHECK_EVERY, state.cloud.wake.notified()).await;
        }
    });
}

async fn next_job(state: &AppState) -> Option<Job> {
    ensure_signed_in(state).await.ok()?;
    if let Some(job) = state.cloud.requested.lock().await.pop_front() {
        return Some(job);
    }
    let enabled: Vec<String> = state.instances.read().await.values()
        .filter(|i| i.config.backup.as_ref().is_some_and(|b| b.cloud))
        .map(|i| i.id.clone())
        .collect();
    let uploads = state.cloud.uploads.lock().await;
    let failures = state.cloud.failures.lock().await;
    enabled.into_iter().find_map(|id| {
        let known = uploads.get(&id).map(Vec::as_slice).unwrap_or_default();
        let job = Job { filename: due_backup(&backup::list_backups(&id), known)?, instance_id: id, is_requested: false };
        failures.get(&job).is_none_or(|f| RETRY_AFTER.get(f.attempts - 1).is_some_and(|wait| f.at.elapsed() >= *wait)).then_some(job)
    })
}

/// The newest verified scheduled backup, unless it or a newer automatic one is in the cloud already.
fn due_backup(backups: &[BackupInfo], uploaded: &[Uploaded]) -> Option<String> {
    let newest = backups.iter().filter(|b| b.scheduled && b.health == Some(Health::Verified)).max_by_key(|b| b.created_at)?;
    uploaded.iter().all(|u| u.filename != newest.filename && (u.is_requested || u.created_at < newest.created_at)).then(|| newest.filename.clone())
}

async fn run_job(state: &AppState, job: Job) {
    *state.cloud.uploading.write().await = Some(job.clone());
    let _ = state.log_tx.send(WsEvent::CloudChanged);
    let result = upload(state, &job).await;
    *state.cloud.uploading.write().await = None;
    match result {
        Ok(()) => {
            tracing::info!("Uploaded {}/{} to Proton Drive", job.instance_id, job.filename);
            state.cloud.failures.lock().await.retain(|other, _| other.instance_id != job.instance_id);
            let _ = state.log_tx.send(WsEvent::BackupChecked { instance_id: job.instance_id });
        }
        Err(CliError::SignedOut) => {
            set_login(state, Login::SignedOut, Some(CliError::SignedOut.to_string())).await;
            warn(state, &job.instance_id, "Proton Drive has signed MSM out, so backups aren't uploaded. Connect it again under Cloud backups.");
        }
        Err(CliError::Failed(error)) => note_failure(state, job, error).await,
    }
    let _ = state.log_tx.send(WsEvent::CloudChanged);
}

async fn note_failure(state: &AppState, job: Job, error: String) {
    tracing::warn!("Uploading {}/{} failed: {}", job.instance_id, job.filename, error);
    let attempts = {
        let mut failures = state.cloud.failures.lock().await;
        let attempts = failures.get(&job).map_or(0, |f| f.attempts) + 1;
        // Only the newest backup is tried, so older failures no longer matter
        failures.retain(|other, _| other.instance_id != job.instance_id || other.is_requested != job.is_requested);
        failures.insert(job.clone(), Failure { attempts, at: Instant::now(), error: error.clone() });
        attempts
    };
    if job.is_requested {
        // Not tried again: the user is there to do it
        warn(state, &job.instance_id, &format!("{} couldn't be uploaded to Proton Drive: {}.", job.filename, error));
    } else if attempts > RETRY_AFTER.len() {
        warn(state, &job.instance_id, &format!("{} couldn't be uploaded to Proton Drive: {}. The local backup is fine.", job.filename, error));
    }
}

fn warn(state: &AppState, instance_id: &str, message: &str) {
    let _ = state.log_tx.send(WsEvent::BackupWarning { instance_id: instance_id.to_string(), message: message.to_string() });
}

async fn upload(state: &AppState, job: &Job) -> Result<(), CliError> {
    let cloud = &state.cloud;
    let path = backup::backup_path(&job.instance_id, &job.filename).map_err(CliError::Failed)?;
    let info = backup::list_backups(&job.instance_id).into_iter()
        .find(|b| b.filename == job.filename)
        .ok_or_else(|| CliError::Failed("The backup was deleted".to_string()))?;
    if info.health != Some(Health::Verified) {
        let (archive, is_world_only) = (path.clone(), info.world_only == Some(true));
        tokio::task::spawn_blocking(move || verify::check_archive(&archive, is_world_only)).await
            .map_err(|e| CliError::Failed(e.to_string()))?
            .map_err(CliError::Failed)?;
    }

    let _in_use = cloud.in_use.lock().await;
    let root = cloud.cli.ensure_folder(proton::ROOT, FOLDER).await?;
    let folder = cloud.cli.ensure_folder(&root, &job.instance_id).await?;
    cloud.cli.upload(&path, &folder).await?;

    let remote = cloud.cli.list(&folder).await?;
    let is_complete = remote.iter().any(|n| n.name() == Some(&job.filename) && n.size() == Some(info.size_bytes));
    if !is_complete {
        return Err(CliError::Failed("The uploaded file isn't complete".to_string()));
    }
    let uploaded = Uploaded { filename: info.filename, size_bytes: info.size_bytes, created_at: info.created_at, is_requested: job.is_requested };
    cloud.change_uploads(&job.instance_id, |list| {
        list.retain(|u| u.filename != uploaded.filename);
        list.push(uploaded);
    }).await.map_err(CliError::Failed)?;

    // The backup is safe; old ones that can't be removed are tried again after the next upload
    if let Err(e) = clean_up(state, &job.instance_id, &remote).await {
        tracing::warn!("Cleaning up old cloud backups of '{}': {}", job.instance_id, e);
    }
    Ok(())
}

/// Deletes the uploads beyond the limit, and forgets ones the user has deleted. Requested and
/// automatic ones have the limit each, so unverified backups never push out verified ones.
async fn clean_up(state: &AppState, instance_id: &str, remote: &[Node]) -> Result<(), String> {
    let keep = state.instances.read().await.get(instance_id)
        .map(|i| i.config.backup.as_ref().map_or(BackupConfig::default().cloud_keep, |b| b.cloud_keep))
        .ok_or("the server was removed from MSM")?;
    let find = |filename: &str| remote.iter().find(|n| n.name() == Some(filename));
    let mut expired = Vec::new();
    state.cloud.change_uploads(instance_id, |list| {
        list.retain(|u| find(&u.filename).is_some());
        list.sort_by_key(|u| std::cmp::Reverse(u.created_at));
        let (requested, automatic): (Vec<_>, Vec<_>) = list.iter().partition(|u| u.is_requested);
        expired = [requested, automatic].iter().flat_map(|group| group.iter().skip(keep.max(1))).map(|u| u.filename.clone()).collect();
    }).await?;
    for filename in expired {
        let Some(node) = find(&filename) else { continue };
        state.cloud.cli.delete(&node.uid).await?;
        state.cloud.change_uploads(instance_id, |list| list.retain(|u| u.filename != filename)).await?;
        tracing::info!("Deleted {}/{} from Proton Drive", instance_id, filename);
    }
    Ok(())
}

// ── Restoring ─────────────────────────────────────────────────────────────────

#[derive(Debug, Serialize)]
pub struct CloudGroup {
    pub instance_id: String,
    pub backups: Vec<Uploaded>,
}

/// Everything in the backup folder, also what another MSM uploaded.
pub async fn list_remote(state: &AppState) -> Result<Vec<CloudGroup>, String> {
    ensure_signed_in(state).await?;
    let _in_use = state.cloud.try_use()?;
    let cli = &state.cloud.cli;
    let has_folder = cli.list(proton::ROOT).await?.iter().any(|n| n.is_folder() && n.name() == Some(FOLDER));
    if !has_folder {
        return Ok(Vec::new());
    }
    let root = format!("{}/{}", proton::ROOT, FOLDER);
    let mut groups = Vec::new();
    for folder in cli.list(&root).await?.iter().filter(|n| n.is_folder()) {
        let Some(name) = folder.name() else { continue };
        let mut backups: Vec<Uploaded> = cli.list(&format!("{}/{}", root, name)).await?.iter().filter_map(as_backup).collect();
        backups.sort_by_key(|b| std::cmp::Reverse(b.created_at));
        if !backups.is_empty() {
            groups.push(CloudGroup { instance_id: name.to_string(), backups });
        }
    }
    groups.sort_by(|a, b| a.instance_id.cmp(&b.instance_id));
    Ok(groups)
}

fn as_backup(node: &Node) -> Option<Uploaded> {
    let filename = node.name().filter(|n| !node.is_folder() && n.ends_with(ARCHIVE_SUFFIX))?;
    Some(Uploaded {
        filename: filename.to_string(),
        size_bytes: node.size()?,
        created_at: backup::parse_backup_timestamp(filename)?,
        is_requested: false,
    })
}

/// Downloads a backup to a temporary file.
pub async fn download(state: &AppState, instance_id: &str, filename: &str) -> Result<Upload, String> {
    ensure_signed_in(state).await?;
    let is_plain = |name: &str| !name.is_empty() && !name.contains(['/', '\\']) && !name.contains("..");
    if !is_plain(instance_id) || !is_plain(filename) {
        return Err("Invalid backup filename".to_string());
    }
    let _in_use = state.cloud.try_use()?;
    let folder = format!("{}/{}/{}", proton::ROOT, FOLDER, instance_id);
    let info = state.cloud.cli.list(&folder).await?.iter().filter_map(as_backup)
        .find(|b| b.filename == filename)
        .ok_or("That backup isn't in Proton Drive any more")?;
    disk::ensure_fits(state.disk_space, "this download", &[(&restore_new::uploads_dir(), info.size_bytes)])?;
    let target = Upload::new(filename)?;
    state.cloud.cli.download(&format!("{}/{}", folder, filename), target.dir()).await?;
    match std::fs::metadata(target.path()) {
        Ok(meta) if meta.len() == info.size_bytes => Ok(target),
        _ => Err("The download isn't complete. Try again.".to_string()),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::backup::tests::instance;
    use crate::config::{BackupConfig, WebConfig};
    use std::os::unix::fs::PermissionsExt;

    pub(crate) fn signed_out() -> Cloud {
        Cloud::new(ProtonCli::new("/no/such/cli".into(), std::env::temp_dir().join("msm-no-cloud")))
    }

    /// Stands in for Proton's CLI, with the same output. Files are in `$D/remote`, and a file's
    /// uid is its name with a prefix.
    const FAKE: &str = r#"#!/bin/bash
D="$(dirname "$0")"; R="$D/remote"; mkdir -p "$R/my-files" "$R/trash"
echo "$*" >> "$D/calls"
[ -f "$D/signed-out" ] && { echo "You need to login first" >&2; exit 1; }
[ -f "$D/broken" ] && { echo "no network" >&2; exit 1; }
node() { local t=file; [ -d "$1" ] && t=folder; printf '{"uid":"uid~%s","name":{"ok":true,"value":"%s"},"type":"%s","activeRevision":{"claimedSize":%s}}' "$(basename "$1")" "$(basename "$1")" "$t" "$(stat -c %s "$1")"; }
SUM='{"transferredItems":1,"transferredBytes":1,"skippedItems":0,"failedItems":0,"failures":[]}'
case "$2" in
list) echo "["; s=""; for f in "$R$3"/*; do [ -e "$f" ] || continue; echo "$s"; node "$f"; s=,; done; echo "]" ;;
create-folder) mkdir "$R$3/$4" || exit 1 ;;
upload) cp "${@: -2:1}" "$R${@: -1}/"; echo "$SUM" ;;
download) cp "$R${@: -2:1}" "${@: -1}/"; echo "$SUM" ;;
trash) n="${3##*uid~}"; mv "$(find "$R/my-files" -name "$n")" "$R/trash/" && echo "[{\"uid\":\"uid~$n\",\"ok\":true}]" ;;
delete) n="${3##*uid~}"; rm "$R/trash/$n" && echo "[{\"uid\":\"uid~$n\",\"ok\":true}]" ;;
esac
"#;

    /// Instance `a` with cloud backups on and a fake Proton Drive in the returned folder
    async fn connected(name: &str) -> (Arc<AppState>, PathBuf, tokio::sync::MutexGuard<'static, ()>) {
        let (state, _, _, guard) = instance(name).await;
        let dir = std::env::temp_dir().join(format!("msm-cloud-{}-{}", name, std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("home")).unwrap();
        std::fs::write(dir.join("proton-drive"), FAKE).unwrap();
        std::fs::set_permissions(dir.join("proton-drive"), std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(dir.join("home/signed-in"), "").unwrap();
        let mut state = Arc::into_inner(state).unwrap();
        state.cloud = Cloud::new(ProtonCli::new(dir.join("proton-drive"), dir.join("home")));
        state.global_config.web = Some(WebConfig { password: Some("x".into()), ..Default::default() });
        state.instances.write().await.get_mut("a").unwrap().config.backup =
            Some(BackupConfig { cloud: true, cloud_keep: 2, ..Default::default() });
        (Arc::new(state), dir, guard)
    }

    async fn verified_backup(state: &Arc<AppState>) -> String {
        let (info, _) = backup::create_regular(state, "a", true).await.unwrap();
        backup::set_health(state, "a", &info.filename, Health::Verified);
        info.filename
    }

    /// pass and gpg may be missing where the tests run
    async fn run_next(state: &AppState) -> bool {
        let uploads = state.cloud.uploads.lock().await.get("a").cloned().unwrap_or_default();
        let Some(filename) = due_backup(&backup::list_backups("a"), &uploads) else { return false };
        run_job(state, Job { instance_id: "a".into(), filename, is_requested: false }).await;
        true
    }

    fn remote(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir.join("remote/my-files/MSM backups/a")).unwrap()
            .flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        names.sort();
        names
    }

    #[tokio::test]
    async fn uploads_verified_backups_and_removes_only_its_own_old_ones() {
        let (state, dir, _guard) = connected("upload").await;
        let (unverified, _) = backup::create_regular(&state, "a", true).await.unwrap();
        backup::set_health(&state, "a", &unverified.filename, Health::Unverified { reason: "crashed".into() });
        assert!(!run_next(&state).await, "not a broken one");

        let first = verified_backup(&state).await;
        assert!(run_next(&state).await);
        assert_eq!(remote(&dir), std::slice::from_ref(&first));
        assert!(!run_next(&state).await, "only once");
        let marked = state.cloud.mark_uploaded("a", backup::list_backups("a")).await;
        assert_eq!(marked.iter().filter(|b| b.is_uploaded).count(), 1);

        // Put there by someone else, older than everything
        let foreign = "2020-01-01_00-00-00.tar.zst";
        std::fs::write(dir.join("remote/my-files/MSM backups/a").join(foreign), "x").unwrap();
        std::fs::create_dir_all(dir.join("remote/trash")).unwrap();
        std::fs::write(dir.join("remote/trash/mine.txt"), "x").unwrap();
        let second = verified_backup(&state).await;
        assert!(run_next(&state).await);
        let third = verified_backup(&state).await;
        assert!(run_next(&state).await);
        assert_eq!(remote(&dir), [foreign.to_string(), second, third]);
        assert!(!dir.join("remote/trash").join(first).exists() && dir.join("remote/trash/mine.txt").exists());

        // Survives a restart
        let reloaded = Cloud::new(ProtonCli::new(dir.join("proton-drive"), dir.join("home")));
        assert_eq!(reloaded.uploads.lock().await["a"].len(), 2);
        assert_eq!(*reloaded.login.read().await, Login::SignedIn);
    }

    async fn run_requested(state: &AppState) {
        let job = state.cloud.requested.lock().await.pop_front().unwrap();
        run_job(state, job).await;
    }

    /// Gives the server the world and start script a working backup has
    async fn make_startable(state: &AppState) {
        let (server, _) = crate::instance::paths(state, "a").await.unwrap();
        let level = fastnbt::to_bytes(&HashMap::from([("Data", 1)])).unwrap();
        let mut gzip = flate2::write::GzEncoder::new(Vec::new(), Default::default());
        std::io::Write::write_all(&mut gzip, &level).unwrap();
        std::fs::create_dir_all(server.join("world")).unwrap();
        std::fs::write(server.join("world/level.dat"), gzip.finish().unwrap()).unwrap();
        std::fs::write(server.join("run.sh"), "").unwrap();
    }

    #[tokio::test]
    async fn requested_backup_needs_no_run_and_never_replaces_automatic_ones() {
        let (state, dir, _guard) = connected("request").await;
        make_startable(&state).await;
        let automatic = verified_backup(&state).await;
        assert!(run_next(&state).await);

        // The server isn't set up for backups, like one that's no longer in use
        state.instances.write().await.get_mut("a").unwrap().config.backup = None;
        let keep = BackupConfig::default().cloud_keep;
        let mut requested = Vec::new();
        for _ in 0..=keep {
            back_up_and_upload(state.clone(), "a".into()).await;
            assert_eq!(status(&state).await.servers[0].activity, Some(Activity::Queued));
            requested.push(state.cloud.requested.lock().await[0].filename.clone());
            run_requested(&state).await;
        }
        let health = backup::list_backups("a").into_iter().find(|b| b.filename == requested[keep]).unwrap().health;
        assert!(matches!(health, Some(Health::Unverified { .. })));
        assert_eq!(status(&state).await.servers[0].activity, None);
        let expected: Vec<String> = std::iter::once(automatic).chain(requested.into_iter().skip(1)).collect();
        assert_eq!(remote(&dir), expected);
    }

    #[tokio::test]
    async fn requested_backup_that_cannot_work_is_refused_at_once() {
        let (state, dir, _guard) = connected("useless").await;
        let (info, _) = backup::create_regular(&state, "a", false).await.unwrap();
        let mut events = state.log_tx.subscribe();
        queue(&state, "a", &info.filename).await.unwrap();
        run_requested(&state).await;
        let is_warned = std::iter::from_fn(|| events.try_recv().ok())
            .any(|e| matches!(e, WsEvent::BackupWarning { message, .. } if message.contains("no readable world")));
        assert!(is_warned);
        assert!(!dir.join("calls").exists(), "nothing was sent");
    }

    #[tokio::test]
    async fn failures_are_retried_then_reported() {
        let (state, dir, _guard) = connected("fail").await;
        verified_backup(&state).await;
        let mut events = state.log_tx.subscribe();
        let mut warnings = || {
            let mut found = vec![];
            while let Ok(event) = events.try_recv() {
                if let WsEvent::BackupWarning { message, .. } = event { found.push(message) }
            }
            found
        };
        std::fs::write(dir.join("broken"), "").unwrap();
        run_next(&state).await;
        run_next(&state).await;
        assert!(warnings().is_empty());
        run_next(&state).await;
        assert!(warnings()[0].contains("no network"));
        std::fs::remove_file(dir.join("broken")).unwrap();

        std::fs::write(dir.join("signed-out"), "").unwrap();
        run_next(&state).await;
        assert!(warnings()[0].contains("signed MSM out"));
        assert_eq!(*state.cloud.login.read().await, Login::SignedOut);
        assert!(!dir.join("home/signed-in").exists());
        assert!(next_job(&state).await.is_none());
    }

    #[test]
    fn newest_scheduled_backup_is_due() {
        let make = |at: i64, scheduled, health| BackupInfo {
            filename: at.to_string(), size_bytes: 1, created_at: at, label: None, pinned: false,
            world_only: None, scheduled, health, is_uploaded: false,
        };
        let ok = || Some(Health::Verified);
        let backups = [make(4, true, Some(Health::Checking)), make(3, false, ok()), make(2, true, ok()), make(1, true, ok())];
        assert_eq!(due_backup(&backups, &[]).as_deref(), Some("2"));
        let uploaded = |at: i64| [Uploaded { filename: at.to_string(), size_bytes: 1, created_at: at, is_requested: false }];
        assert!(due_backup(&backups, &uploaded(1)).is_some());
        assert!(due_backup(&backups, &uploaded(3)).is_none(), "a newer one is there");
        let requested = |at: i64| uploaded(at).map(|u| Uploaded { is_requested: true, ..u });
        assert!(due_backup(&backups, &requested(3)).is_some(), "a requested one may not work");
        assert!(due_backup(&backups, &requested(2)).is_none(), "the same file");
    }
}
