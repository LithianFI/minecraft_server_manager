//! The one way any update is applied: prepare while the server is still up, warn players, stop,
//! back up, install, start as a test, and roll back if anything goes wrong.

use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use tokio::sync::Notify;

use crate::state::{AppState, InstanceStatus, WsEvent};
use crate::{backup, datapack_mgr, instance, mod_mgr, modpack, restart, setup};

const MAX_WARNING_SECS: u64 = 3600;
pub type InstallerLog = Arc<dyn Fn(String) -> WsEvent + Send + Sync + 'static>;

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum UpdateRequest {
    /// Loader and Minecraft version
    Version { minecraft_version: String, loader_version: String },
    /// `installed_version_id` is only needed when MSM hasn't recorded the installed version
    Modpack { version_id: String, #[serde(default)] installed_version_id: Option<String> },
    Mods { project_ids: Vec<String> },
    Datapacks { project_ids: Vec<String> },
}

// ── Progress ──────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    /// Checking and downloading; the server is untouched
    Preparing,
    /// Players are being warned
    Countdown,
    /// The server is stopped and its files are changing: too late to cancel
    Working,
    Done,
    Failed,
    Cancelled,
}

impl Phase {
    fn is_finished(self) -> bool {
        matches!(self, Phase::Done | Phase::Failed | Phase::Cancelled)
    }

    fn can_cancel(self) -> bool {
        matches!(self, Phase::Preparing | Phase::Countdown)
    }
}

/// The progress of an instance's current or last update.
#[derive(Clone, Serialize)]
pub struct UpdateStatus {
    pub phase: Phase,
    pub lines: Vec<String>,
    pub error: Option<String>,
}

pub struct UpdateJob {
    instance_id: String,
    log_tx: tokio::sync::broadcast::Sender<WsEvent>,
    status: Mutex<UpdateStatus>,
    cancel: Notify,
}

impl UpdateJob {
    fn new(state: &AppState, instance_id: &str) -> Self {
        UpdateJob {
            instance_id: instance_id.to_string(),
            log_tx: state.log_tx.clone(),
            status: Mutex::new(UpdateStatus { phase: Phase::Preparing, lines: Vec::new(), error: None }),
            cancel: Notify::new(),
        }
    }

    pub fn status(&self) -> UpdateStatus {
        self.lock().clone()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, UpdateStatus> {
        self.status.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn record(&self, message: String) -> WsEvent {
        self.lock().lines.push(message.clone());
        WsEvent::UpdateLog { instance_id: self.instance_id.clone(), message }
    }

    pub fn log(&self, message: impl Into<String>) {
        let event = self.record(message.into());
        let _ = self.log_tx.send(event);
    }

    /// For installers, which send the event themselves
    pub fn installer_log(self: &Arc<Self>) -> InstallerLog {
        let job = self.clone();
        Arc::new(move |message| job.record(message))
    }

    /// Fails once the update was cancelled, so a cancel and the next step can't both win.
    fn enter(&self, phase: Phase) -> Result<(), Failure> {
        {
            let mut status = self.lock();
            if status.phase == Phase::Cancelled {
                return Err(Failure::Cancelled);
            }
            status.phase = phase;
        }
        self.announce(phase);
        Ok(())
    }

    fn announce(&self, phase: Phase) {
        let _ = self.log_tx.send(WsEvent::UpdatePhase { instance_id: self.instance_id.clone(), phase });
    }

    fn cancel(&self) -> Result<(), String> {
        let mut status = self.lock();
        if !status.phase.can_cancel() {
            return Err("It's too late to cancel this update.".to_string());
        }
        status.phase = Phase::Cancelled;
        self.cancel.notify_one();
        Ok(())
    }

    /// Runs `step` unless the update gets cancelled first.
    async fn cancellable<T>(&self, step: impl Future<Output = T>) -> Result<T, Failure> {
        tokio::select! {
            result = step => Ok(result),
            _ = self.cancel.notified() => Err(Failure::Cancelled),
        }
    }
}

#[derive(Debug)]
enum Failure {
    Cancelled,
    Error(String),
}

impl From<String> for Failure {
    fn from(e: String) -> Self {
        Failure::Error(e)
    }
}

// ── Entry points ──────────────────────────────────────────────────────────────

/// Starts an update in the background; it reports through events and [`status`].
pub async fn start(state: Arc<AppState>, instance_id: &str, request: UpdateRequest, warning_secs: u64) -> Result<(), String> {
    let job = {
        let mut instances = state.instances.write().await;
        let inst = instances.get_mut(instance_id).ok_or_else(|| format!("Instance '{}' not found", instance_id))?;
        if inst.update.as_ref().is_some_and(|j| !j.status().phase.is_finished() || Arc::strong_count(j) > 1) {
            return Err("An update of this server is already running.".to_string());
        }
        let job = Arc::new(UpdateJob::new(&state, instance_id));
        inst.update = Some(job.clone());
        job
    };
    job.announce(Phase::Preparing);
    tokio::spawn(run(state, instance_id.to_string(), job, request, warning_secs.min(MAX_WARNING_SECS)));
    Ok(())
}

pub async fn status(state: &AppState, instance_id: &str) -> Option<UpdateStatus> {
    state.instances.read().await.get(instance_id)?.update.as_ref().map(|job| job.status())
}

pub async fn cancel(state: &AppState, instance_id: &str) -> Result<(), String> {
    let job = state.instances.read().await.get(instance_id).and_then(|i| i.update.clone());
    job.ok_or("No update is running.")?.cancel()
}

// ── The update itself ─────────────────────────────────────────────────────────

/// Everything an update needs, downloaded.
enum Prepared {
    Version(Box<setup::VersionUpdate>),
    Modpack(modpack::ModpackUpdate),
    Mods(mod_mgr::ModsUpdate),
    Datapacks(datapack_mgr::DatapacksUpdate),
}

async fn prepare(state: &Arc<AppState>, id: &str, request: UpdateRequest, job: &UpdateJob) -> Result<Prepared, String> {
    Ok(match request {
        UpdateRequest::Version { minecraft_version, loader_version } => {
            Prepared::Version(Box::new(setup::prepare_version_update(state, id, minecraft_version, loader_version, job).await?))
        }
        UpdateRequest::Modpack { version_id, installed_version_id } => {
            Prepared::Modpack(modpack::prepare_modpack_update(state, id, version_id, installed_version_id, job).await?)
        }
        UpdateRequest::Mods { project_ids } => Prepared::Mods(mod_mgr::prepare_updates(state, id, &project_ids, job).await?),
        UpdateRequest::Datapacks { project_ids } => {
            Prepared::Datapacks(datapack_mgr::prepare_updates(state, id, &project_ids, job).await?)
        }
    })
}

impl Prepared {
    fn backup_label(&self) -> String {
        match self {
            Prepared::Version(u) => u.backup_label(),
            Prepared::Modpack(u) => u.backup_label(),
            Prepared::Mods(u) => u.backup_label(),
            Prepared::Datapacks(u) => u.backup_label(),
        }
    }

    async fn install(&self, state: &Arc<AppState>, id: &str, job: &Arc<UpdateJob>) -> Result<(), String> {
        match self {
            Prepared::Version(u) => u.install(state, id, job).await,
            Prepared::Modpack(u) => u.install(state, id, job).await,
            Prepared::Mods(u) => u.install(state, id, job).await,
            Prepared::Datapacks(u) => u.install(state, id, job).await,
        }
    }

    async fn test_start(&self, state: &Arc<AppState>, id: &str, job: &Arc<UpdateJob>) -> Result<TestStart, String> {
        match self {
            // Other builds of the loader are tried before giving up
            Prepared::Version(u) => u.test_start(state, id, job).await,
            _ => {
                job.log("Test-starting the server…");
                match try_start(state, id, job).await {
                    Ok(result) => Ok(result),
                    Err(crash) => Err(format!("The updated server crashed: {}", crash)),
                }
            }
        }
    }

    fn changes_player_mods(&self) -> bool {
        !matches!(self, Prepared::Datapacks(_))
    }
}

async fn run(state: Arc<AppState>, id: String, job: Arc<UpdateJob>, request: UpdateRequest, warning_secs: u64) {
    let result = perform(&state, &id, &job, request, warning_secs).await;
    let (phase, error) = match result {
        Ok(()) => {
            job.log("✓ Update finished.");
            (Phase::Done, None)
        }
        Err(Failure::Cancelled) => (Phase::Cancelled, Some("Update cancelled. Nothing was changed.".to_string())),
        Err(Failure::Error(e)) => {
            tracing::error!("Update of '{}' failed: {}", id, e);
            (Phase::Failed, Some(e))
        }
    };
    {
        let mut status = job.lock();
        status.phase = phase;
        status.error = error.clone();
    }
    let versions = {
        let instances = state.instances.read().await;
        instances.get(&id).map(|i| (i.config.instance.minecraft_version.clone(), i.config.instance.loader_version.clone().unwrap_or_default()))
    };
    if error.is_none() {
        crate::update_check::recheck(state.clone(), id.clone());
    }
    // A new update may start as soon as this one is announced as finished
    drop(job);
    let _ = state.log_tx.send(match (error, versions) {
        (None, Some((minecraft_version, loader_version))) => WsEvent::UpdateDone { instance_id: id, minecraft_version, loader_version },
        (error, _) => WsEvent::UpdateFailed { instance_id: id, error: error.unwrap_or_else(|| "The server was removed.".to_string()) },
    });
}

async fn perform(state: &Arc<AppState>, id: &str, job: &Arc<UpdateJob>, request: UpdateRequest, warning_secs: u64) -> Result<(), Failure> {
    let prepared = job.cancellable(prepare(state, id, request, job)).await??;
    apply(state, id, job, prepared, warning_secs).await
}

async fn apply(state: &Arc<AppState>, id: &str, job: &Arc<UpdateJob>, prepared: Prepared, warning_secs: u64) -> Result<(), Failure> {
    // Before players are warned or the server is stopped
    backup::ensure_room_for_update(state, id).await?;
    let was_running = !is_stopped(state, id).await;
    if was_running {
        job.enter(Phase::Countdown)?;
        job.cancellable(warn_players(state, id, job, warning_secs)).await.inspect_err(|_| {
            let (state, id) = (state.clone(), id.to_string());
            tokio::spawn(async move { restart::say(&state, &id, "The update was cancelled.").await });
        })?;
    }
    job.enter(Phase::Working)?;

    let result = change_server(state, id, job, &prepared, was_running).await;
    if result.is_ok() && prepared.changes_player_mods() {
        crate::distribution::announce_update(state, id).await;
    }
    Ok(result?)
}

async fn is_stopped(state: &AppState, id: &str) -> bool {
    let instances = state.instances.read().await;
    instances.get(id).is_none_or(|i| matches!(i.status, InstanceStatus::Stopped | InstanceStatus::Crashed))
}

async fn warn_players(state: &AppState, id: &str, job: &UpdateJob, warning_secs: u64) {
    let online = state.instances.read().await.get(id).map_or(0, |i| i.players.len());
    if online > 0 && warning_secs > 0 {
        job.log(format!("Warning {} player{} — stopping in {} seconds…", online, if online == 1 { "" } else { "s" }, warning_secs));
        restart::send_countdown(state, id, warning_secs, "Server stopping for an update").await;
        restart::say(state, id, "Server is stopping for an update. It will be back soon!").await;
    }
    // Stopping now would spoil a backup that is being made
    backup::wait_for_backup(state, id).await;
}

/// Stops the server, applies the update and leaves the server the way it was: running or
/// stopped, and on the old version if the update failed.
async fn change_server(state: &Arc<AppState>, id: &str, job: &Arc<UpdateJob>, prepared: &Prepared, was_running: bool) -> Result<(), String> {
    let files = match stop_and_lock(state, id, job).await {
        Ok(files) => files,
        Err(e) => return Err(bring_back(state, id, was_running, e).await),
    };

    job.log("Taking a full backup before changing anything…");
    let backup = match backup::do_create_update_backup(state, id, prepared.backup_label()).await {
        Ok(info) => info.filename,
        Err(e) => {
            drop(files);
            return Err(bring_back(state, id, was_running, format!("The backup failed, so nothing was changed: {}", e)).await);
        }
    };

    // Until this is over, starts and crashes aren't news and don't trigger auto-restarts
    set_test_starting(state, id, true).await;
    let result = install_and_test(state, id, job, prepared, was_running).await;
    let Err(error) = result else {
        set_test_starting(state, id, false).await;
        drop(files);
        if !is_stopped(state, id).await {
            // The test start is the real one now, so tell whoever ignored it
            let _ = state.log_tx.send(WsEvent::StateChanged { instance_id: id.to_string(), status: InstanceStatus::Running });
        }
        return Ok(());
    };

    job.log(format!("✗ {}", error));
    job.log("Restoring the backup from before the update…");
    let rolled_back = roll_back(state, id, &backup).await;
    set_test_starting(state, id, false).await;
    drop(files);
    match rolled_back {
        Ok(()) => {
            job.log("Everything is back to how it was.");
            Err(bring_back(state, id, was_running, format!("{} The update was undone.", with_full_stop(&error))).await)
        }
        Err(e) => Err(format!(
            "{} Undoing the update failed too: {}. Restore the backup {} on the Backups page before starting the server.",
            with_full_stop(&error), e, backup
        )),
    }
}

fn with_full_stop(text: &str) -> String {
    format!("{}.", text.trim_end_matches('.'))
}

async fn stop_and_lock(state: &Arc<AppState>, id: &str, job: &UpdateJob) -> Result<tokio::sync::OwnedMutexGuard<()>, String> {
    if !is_stopped(state, id).await {
        job.log("Stopping the server…");
        // Fails if it is already stopping, which is fine
        let _ = instance::stop_instance(state.clone(), id).await;
        if !instance::wait_until_stopped(state, id).await {
            return Err("The server didn't stop in time, so nothing was changed.".to_string());
        }
    }
    instance::lock_files(state, id).await
}

/// Starts the server again after a failed update if it was running before. Returns the error
/// to report.
async fn bring_back(state: &Arc<AppState>, id: &str, was_running: bool, error: String) -> String {
    if !was_running || !is_stopped(state, id).await {
        return error;
    }
    match instance::start_instance(state.clone(), id).await {
        Ok(()) => format!("{} The server is starting again.", with_full_stop(&error)),
        Err(e) => format!("{} The server couldn't be started again: {}", with_full_stop(&error), e),
    }
}

async fn install_and_test(state: &Arc<AppState>, id: &str, job: &Arc<UpdateJob>, prepared: &Prepared, keep_running: bool) -> Result<(), String> {
    prepared.install(state, id, job).await?;
    match prepared.test_start(state, id, job).await? {
        TestStart::NotTested => {}
        TestStart::Running if keep_running => job.log("✓ The server started and is open to players again."),
        TestStart::Running => {
            job.log("✓ The server started. Stopping it again, because it wasn't running before…");
            let _ = instance::stop_instance(state.clone(), id).await;
            if !instance::wait_until_stopped(state, id).await {
                job.log("⚠ The server is taking a long time to stop.");
            }
        }
    }
    Ok(())
}

async fn roll_back(state: &Arc<AppState>, id: &str, backup: &str) -> Result<(), String> {
    if !is_stopped(state, id).await {
        let _ = instance::stop_instance(state.clone(), id).await;
        if !instance::wait_until_stopped(state, id).await {
            return Err("the server didn't stop".to_string());
        }
    }
    backup::roll_back(state, id, backup).await?;
    // The crash belonged to the files that are gone now
    instance::clear_crash(state, id).await;
    Ok(())
}

async fn set_test_starting(state: &AppState, id: &str, on: bool) {
    if let Some(inst) = state.instances.write().await.get_mut(id) {
        inst.test_starting = on;
    }
}

// ── Test starts ───────────────────────────────────────────────────────────────

#[derive(Debug, PartialEq)]
pub enum TestStart {
    Running,
    /// It couldn't be tried, e.g. because another server is running, or somebody stopped it
    NotTested,
}

/// Starts the updated server and waits until it's up. The error describes the crash.
pub async fn try_start(state: &Arc<AppState>, id: &str, job: &UpdateJob) -> Result<TestStart, String> {
    if let Err(e) = instance::start_during_update(state.clone(), id).await {
        job.log(format!("⚠ Skipped the test start: {}", e));
        return Ok(TestStart::NotTested);
    }
    let mut was_stopped_by_someone = false;
    loop {
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        let instances = state.instances.read().await;
        let Some(inst) = instances.get(id) else { return Ok(TestStart::NotTested) };
        match inst.status {
            InstanceStatus::Starting => {}
            InstanceStatus::Running => return Ok(TestStart::Running),
            InstanceStatus::Crashed => return Err(describe_crash(inst.last_crash.as_ref())),
            InstanceStatus::Stopping => was_stopped_by_someone = true,
            InstanceStatus::Stopped if was_stopped_by_someone => {
                job.log("⚠ The test start was interrupted: the server was stopped.");
                return Ok(TestStart::NotTested);
            }
            InstanceStatus::Stopped => return Err("it closed before it had finished starting".to_string()),
        }
    }
}

fn describe_crash(summary: Option<&crate::crash::CrashSummary>) -> String {
    let parts: Vec<&str> = summary
        .map(|s| [&s.description, &s.exception, &s.suspected_mods].into_iter().flatten().map(String::as_str).collect())
        .unwrap_or_default();
    if parts.is_empty() { "no details in the log".to_string() } else { parts.join(" · ") }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backup::{list_backups, tests::instance};
    use crate::instance::tests::wait_for;
    use std::path::Path;

    /// The server has mod `m-1.jar`; the update replaces it with `m-2.jar`, holding `content`.
    /// The server crashes when that's "bad".
    async fn setup_server(state: &AppState, server: &Path, meta: &Path, content: &str) -> (Prepared, Arc<UpdateJob>) {
        let script = std::fs::read_to_string(server.join("run.sh")).unwrap();
        std::fs::write(server.join("run.sh"), format!("grep -qs bad mods/m-2.jar && exit 1\n{script}")).unwrap();
        std::fs::create_dir_all(server.join("mods")).unwrap();
        std::fs::write(server.join("mods/m-1.jar"), "old").unwrap();
        mod_mgr::write_lock(meta, &mod_mgr::tests::lock_with("m")).unwrap();
        let job = Arc::new(UpdateJob::new(state, "a"));
        (Prepared::Mods(mod_mgr::tests::mods_update("m", content)), job)
    }

    async fn status_of(state: &AppState) -> InstanceStatus {
        state.instances.read().await["a"].status.clone()
    }

    async fn stop(state: &Arc<AppState>) {
        instance::stop_instance(state.clone(), "a").await.unwrap();
        wait_for(state, InstanceStatus::Stopped).await;
    }

    #[tokio::test]
    async fn successful_update_leaves_a_running_server_running() {
        let (state, server, meta, _guard) = instance("update-ok").await;
        let (prepared, job) = setup_server(&state, &server, &meta, "good").await;
        instance::start_instance(state.clone(), "a").await.unwrap();
        wait_for(&state, InstanceStatus::Running).await;

        apply(&state, "a", &job, prepared, 60).await.unwrap();
        assert_eq!(status_of(&state).await, InstanceStatus::Running);
        assert!(server.join("mods/m-2.jar").exists() && !server.join("mods/m-1.jar").exists());
        assert_eq!(list_backups("a")[0].label.as_deref(), Some("Before updating m to 2"));
        assert!(!state.instances.read().await["a"].test_starting);
        stop(&state).await;
    }

    #[tokio::test]
    async fn successful_update_leaves_a_stopped_server_stopped() {
        let (state, server, meta, _guard) = instance("update-stopped").await;
        let (prepared, job) = setup_server(&state, &server, &meta, "good").await;
        apply(&state, "a", &job, prepared, 60).await.unwrap();
        assert_eq!(status_of(&state).await, InstanceStatus::Stopped);
        assert!(server.join("starts").exists(), "it was test-started");
        assert!(server.join("mods/m-2.jar").exists());
        instance::ensure_files_free(&state, "a").await.unwrap();
    }

    #[tokio::test]
    async fn crash_rolls_back_and_brings_the_server_back() {
        let (state, server, meta, _guard) = instance("update-crash").await;
        let (prepared, job) = setup_server(&state, &server, &meta, "bad").await;
        instance::start_instance(state.clone(), "a").await.unwrap();
        wait_for(&state, InstanceStatus::Running).await;

        let Err(Failure::Error(error)) = apply(&state, "a", &job, prepared, 0).await else { panic!("should fail") };
        assert!(error.contains("crashed") && error.contains("undone") && error.contains("starting again"), "{error}");
        wait_for(&state, InstanceStatus::Running).await;
        assert!(server.join("mods/m-1.jar").exists() && !server.join("mods/m-2.jar").exists());
        assert_eq!(mod_mgr::read_lock(&meta).mods[0].filename, "m-1.jar");
        assert_eq!(list_backups("a").len(), 1, "the failed state isn't backed up");
        assert!(state.instances.read().await["a"].last_crash.is_none());
        stop(&state).await;
    }

    #[tokio::test]
    async fn crash_leaves_a_stopped_server_stopped() {
        let (state, server, meta, _guard) = instance("update-crash-stopped").await;
        let (prepared, job) = setup_server(&state, &server, &meta, "bad").await;
        assert!(apply(&state, "a", &job, prepared, 0).await.is_err());
        assert_eq!(status_of(&state).await, InstanceStatus::Stopped);
        assert!(server.join("mods/m-1.jar").exists());
    }

    #[tokio::test]
    async fn cancelling_the_countdown_changes_nothing() {
        let (state, server, meta, _guard) = instance("update-cancel").await;
        let (prepared, job) = setup_server(&state, &server, &meta, "good").await;
        instance::start_instance(state.clone(), "a").await.unwrap();
        wait_for(&state, InstanceStatus::Running).await;
        state.instances.write().await.get_mut("a").unwrap().players.insert("Steve".into());

        let updating = tokio::spawn({
            let (state, job) = (state.clone(), job.clone());
            async move { apply(&state, "a", &job, prepared, 60).await }
        });
        while job.status().phase != Phase::Countdown {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        job.cancel().unwrap();
        assert!(matches!(updating.await.unwrap(), Err(Failure::Cancelled)));
        assert_eq!(status_of(&state).await, InstanceStatus::Running);
        assert!(server.join("mods/m-1.jar").exists() && list_backups("a").is_empty());
        assert!(job.cancel().is_err(), "only once");
        stop(&state).await;
    }

    #[tokio::test]
    async fn failed_backup_brings_the_server_back_unchanged() {
        let (state, server, meta, _guard) = instance("update-nobackup").await;
        let (prepared, job) = setup_server(&state, &server, &meta, "good").await;
        instance::start_instance(state.clone(), "a").await.unwrap();
        wait_for(&state, InstanceStatus::Running).await;
        // A file where the backup folder should be
        std::fs::create_dir_all(backup::backup_dir("a").parent().unwrap()).unwrap();
        std::fs::write(backup::backup_dir("a"), "").unwrap();
        let result = apply(&state, "a", &job, prepared, 0).await;
        std::fs::remove_file(backup::backup_dir("a")).unwrap();
        assert!(matches!(result, Err(Failure::Error(e)) if e.contains("nothing was changed")));
        wait_for(&state, InstanceStatus::Running).await;
        assert!(server.join("mods/m-1.jar").exists());
        stop(&state).await;
    }

    #[tokio::test]
    async fn full_disk_stops_an_update_before_anything_happens() {
        let (mut state, server, meta, _guard) = instance("update-full-disk").await;
        Arc::get_mut(&mut state).unwrap().disk_space = crate::disk::tests::nearly_full;
        let (prepared, job) = setup_server(&state, &server, &meta, "good").await;
        instance::start_instance(state.clone(), "a").await.unwrap();
        wait_for(&state, InstanceStatus::Running).await;
        state.instances.write().await.get_mut("a").unwrap().players.insert("Steve".into());

        let result = apply(&state, "a", &job, prepared, 60).await;
        assert!(matches!(result, Err(Failure::Error(e)) if e.contains("Not enough disk space")));
        assert_eq!(status_of(&state).await, InstanceStatus::Running);
        assert_eq!(job.status().phase, Phase::Preparing, "nobody was warned");
        assert!(backup::do_create_backup(&state, "a").await.unwrap_err().contains("Not enough disk space"));
        assert!(list_backups("a").is_empty() && server.join("mods/m-1.jar").exists());
        stop(&state).await;
    }

    #[tokio::test]
    async fn one_update_at_a_time_and_failures_are_reported() {
        let (state, _server, _meta, _guard) = instance("update-single").await;
        let mut events = state.log_tx.subscribe();
        let request = UpdateRequest::Mods { project_ids: vec!["x".into()] };
        start(state.clone(), "a", request.clone(), 0).await.unwrap();
        assert!(start(state.clone(), "a", request.clone(), 0).await.is_err());
        while !matches!(events.recv().await, Ok(WsEvent::UpdateFailed { .. })) {}
        let status = status(&state, "a").await.unwrap();
        assert_eq!((status.phase, status.error.as_deref()), (Phase::Failed, Some("There's nothing to update.")));
        start(state.clone(), "a", request, 0).await.unwrap();
    }

    #[test]
    fn parses_requests() {
        let r: UpdateRequest = serde_json::from_str(r#"{"kind":"modpack","version_id":"v"}"#).unwrap();
        assert!(matches!(r, UpdateRequest::Modpack { installed_version_id: None, .. }));
    }
}
