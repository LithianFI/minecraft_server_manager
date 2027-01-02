//! Checks that a backup holds a working server, so a server that has been broken for days can't
//! quietly replace the good backups.
//!
//! A backup is verified when the server it was made from kept running properly (and was running
//! the files that were backed up), and the archive can be read back completely.

use std::collections::HashMap;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Local, Utc};
use serde::{Deserialize, Serialize};

use crate::backup::{self, BackupInfo};
use crate::state::{AppState, InstanceState, InstanceStatus, WsEvent};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum Health {
    Checking,
    Verified,
    Unverified { reason: String },
}

/// How a server's last run went.
#[derive(Debug, Clone, PartialEq)]
pub struct RunEnd {
    pub run_id: u64,
    /// Stopped normally, without writing a crash report
    pub is_clean: bool,
    /// From when it was ready for players
    pub ran_for: Duration,
    pub files: u64,
}

pub struct Limits {
    /// How long the server must have run altogether
    pub run: Duration,
    /// How long it must keep running after the backup
    pub after: Duration,
    pub poll: Duration,
}

pub const LIMITS: Limits = Limits {
    run: Duration::from_secs(15 * 60),
    after: Duration::from_secs(10 * 60),
    poll: Duration::from_secs(15),
};

const MAX_CRASHES_PER_DAY: usize = 2;
const DAY_SECS: i64 = 86_400;
const MIN_STALE_SECS: i64 = 3 * DAY_SECS;
const MONITOR_EVERY: Duration = Duration::from_secs(3600);

/// Identifies the files that decide whether the server starts: its mods and start files. Configs
/// aren't included, because servers rewrite those themselves.
pub fn fingerprint(server: &Path) -> u64 {
    let describe = |path: &Path| {
        let meta = std::fs::metadata(path).ok().filter(|m| m.is_file())?;
        Some((path.file_name()?.to_os_string(), meta.len(), meta.modified().ok()?))
    };
    let mut files: Vec<_> = std::fs::read_dir(server.join("mods"))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| describe(&e.path()))
        .collect();
    files.extend(["run.sh", "user_jvm_args.txt"].iter().filter_map(|name| describe(&server.join(name))));
    files.sort();
    let mut hasher = DefaultHasher::new();
    files.hash(&mut hasher);
    hasher.finish()
}

/// Checks a new backup and records the result with it. `run_id` is the run that was backed up, or
/// None for a stopped server. Takes a while: the server has to keep running first.
pub async fn check_backup(state: &Arc<AppState>, instance_id: &str, info: &BackupInfo, run_id: Option<u64>, limits: &Limits) {
    backup::set_health(state, instance_id, &info.filename, Health::Checking);
    let health = match run_checks(state, instance_id, info, run_id, limits).await {
        Ok(()) => Health::Verified,
        Err(reason) => {
            tracing::warn!("Backup {}/{} isn't verified: {}", instance_id, info.filename, reason);
            // Someone backing up a stopped server sees the result on the Backups page
            if run_id.is_some() {
                let _ = state.log_tx.send(WsEvent::BackupWarning {
                    instance_id: instance_id.to_string(),
                    message: format!("The newest backup may not be a working server: {}. Older verified backups are kept.", reason),
                });
            }
            Health::Unverified { reason }
        }
    };
    backup::set_health(state, instance_id, &info.filename, health);
    state.cloud.wake.notify_one();
}

async fn run_checks(state: &AppState, instance_id: &str, info: &BackupInfo, run_id: Option<u64>, limits: &Limits) -> Result<(), String> {
    let (server, _) = crate::instance::paths(state, instance_id).await?;
    // Compared as they are now, since they may be changed while the server is being watched
    let backed_up = tokio::task::spawn_blocking(move || fingerprint(&server)).await.map_err(|e| e.to_string())?;
    let started_with = match run_id {
        Some(run_id) => watch_run(state, instance_id, run_id, limits).await?,
        None => last_run(state, instance_id, limits).await?,
    };
    if backed_up != started_with {
        return Err("its mods or start files were changed after the server was started, so they haven't been tried yet".to_string());
    }
    let crashes = state.metrics_db.query_events(instance_id, Utc::now().timestamp() - DAY_SECS)
        .iter().filter(|e| e.event_type == "crashed").count();
    if crashes > MAX_CRASHES_PER_DAY {
        return Err(format!("the server crashed {} times in the last day", crashes));
    }
    let (archive, world_only) = (backup::backup_path(instance_id, &info.filename)?, info.world_only == Some(true));
    tokio::task::spawn_blocking(move || check_archive(&archive, world_only)).await.map_err(|e| e.to_string())?
}

/// Waits until the run has proven itself; returns the files it started with.
async fn watch_run(state: &AppState, instance_id: &str, run_id: u64, limits: &Limits) -> Result<u64, String> {
    let backed_up_at = std::time::Instant::now();
    loop {
        {
            let instances = state.instances.read().await;
            let inst = instances.get(instance_id).ok_or("the server was removed from MSM")?;
            if let Some(end) = inst.last_run.as_ref().filter(|end| end.run_id == run_id) {
                return judge(end, limits);
            }
            if inst.run_id != run_id {
                return Err("MSM lost track of the server".to_string());
            }
            if inst.status == InstanceStatus::Running && uptime(inst) >= limits.run && backed_up_at.elapsed() >= limits.after {
                return Ok(inst.files_at_start);
            }
        }
        tokio::time::sleep(limits.poll).await;
    }
}

async fn last_run(state: &AppState, instance_id: &str, limits: &Limits) -> Result<u64, String> {
    let instances = state.instances.read().await;
    let inst = instances.get(instance_id).ok_or("the server was removed from MSM")?;
    // An update or restore gives the instance a new run ID
    match inst.last_run.as_ref().filter(|end| end.run_id == inst.run_id) {
        Some(end) => judge(end, limits),
        None => Err("the server hasn't run since it was last changed or MSM was started".to_string()),
    }
}

fn judge(end: &RunEnd, limits: &Limits) -> Result<u64, String> {
    if !end.is_clean {
        return Err(format!("the server crashed after running for {} min", end.ran_for.as_secs() / 60));
    }
    if end.ran_for < limits.run {
        return Err(format!("the server only ran for {} min, which is too short to tell", end.ran_for.as_secs() / 60));
    }
    Ok(end.files)
}

pub fn uptime(inst: &InstanceState) -> Duration {
    inst.ready_at.and_then(|at| (Utc::now() - at).to_std().ok()).unwrap_or_default()
}

/// Reads the whole archive, which fails if any of it is damaged, and looks for what a server needs.
pub(crate) fn check_archive(archive: &Path, world_only: bool) -> Result<(), String> {
    let damaged = |e: std::io::Error| format!("the backup file is damaged ({})", e);
    let mut has_start_script = false;
    let mut has_world = false;
    let mut tar = backup::open_archive(archive)?;
    for entry in tar.entries().map_err(damaged)? {
        let mut entry = entry.map_err(damaged)?;
        let path = entry.path().map_err(damaged)?.into_owned();
        let path = path.strip_prefix(".").unwrap_or(&path);
        if path == Path::new("run.sh") {
            has_start_script = true;
        } else if path.components().count() == 2 && path.ends_with("level.dat") {
            let mut bytes = Vec::new();
            std::io::Read::read_to_end(&mut entry, &mut bytes).map_err(damaged)?;
            has_world |= is_level_readable(&bytes);
        }
    }
    // Up to the end, where the checksum is
    std::io::copy(&mut tar.into_inner(), &mut std::io::sink()).map_err(damaged)?;
    if !has_world {
        return Err("the backup has no readable world".to_string());
    }
    if !has_start_script && !world_only {
        return Err("the backup has no run.sh".to_string());
    }
    Ok(())
}

fn is_level_readable(gzipped: &[u8]) -> bool {
    let mut nbt = Vec::new();
    std::io::Read::read_to_end(&mut flate2::read::GzDecoder::new(gzipped), &mut nbt).is_ok()
        && fastnbt::from_bytes::<fastnbt::Value>(&nbt).is_ok()
}

// ── Warning when there is no recent working backup ───────────────────────────

/// Servers with scheduled backups that are in use but have gone too long without a verified one.
pub fn start_monitor(state: Arc<AppState>) {
    tokio::spawn(async move {
        let mut warned: HashMap<String, i64> = HashMap::new();
        loop {
            tokio::time::sleep(MONITOR_EVERY).await;
            let now = Utc::now().timestamp();
            for (instance_id, message) in stale_backups(&state, now).await {
                if warned.get(&instance_id).is_some_and(|at| now - at < DAY_SECS) {
                    continue;
                }
                warned.insert(instance_id.clone(), now);
                let _ = state.log_tx.send(WsEvent::BackupWarning { instance_id, message });
            }
        }
    });
}

async fn stale_backups(state: &AppState, now: i64) -> Vec<(String, String)> {
    let instances = state.instances.read().await;
    instances.values()
        // A server that was stopped on purpose has nothing new to back up
        .filter(|i| i.status != InstanceStatus::Stopped)
        .filter_map(|i| {
            let config = i.config.backup.as_ref().filter(|b| b.enabled)?;
            let message = stale_message(&backup::list_backups(&i.id), max_age(config.effective_schedule()), now)?;
            Some((i.id.clone(), message))
        })
        .collect()
}

/// Two missed backups, but at least a few days.
fn max_age(schedule: &str) -> i64 {
    let gap = crate::scheduler::parse_cron(schedule).ok().and_then(|s| {
        let mut times = s.upcoming(Local);
        Some((times.next()? - times.next()?).num_seconds().abs())
    });
    MIN_STALE_SECS.max(gap.unwrap_or(0) * 2 + DAY_SECS)
}

fn stale_message(backups: &[BackupInfo], max_age: i64, now: i64) -> Option<String> {
    let newest_verified = backups.iter().filter(|b| b.health == Some(Health::Verified)).map(|b| b.created_at).max();
    // Without one, count from the first backup that was checked; older ones never were
    let since = newest_verified.or_else(|| backups.iter().filter(|b| b.health.is_some()).map(|b| b.created_at).min())?;
    if now - since <= max_age {
        return None;
    }
    let date = DateTime::from_timestamp(since, 0)?.with_timezone(&Local).format("%Y-%m-%d");
    Some(match newest_verified {
        Some(_) => format!("The last backup known to work is from {}. Check whether the server runs properly.", date),
        None => format!("None of the backups since {} are known to work. Check whether the server runs properly.", date),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backup::tests::instance;
    use crate::instance::{start_instance, stop_instance, tests::wait_for};
    use std::path::PathBuf;

    const QUICK: Limits = Limits { run: Duration::from_millis(300), after: Duration::from_millis(300), poll: Duration::from_millis(20) };

    fn write_level(server: &Path) {
        let level = HashMap::from([("Data", HashMap::from([("DataVersion", 3955)]))]);
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        std::io::Write::write_all(&mut gz, &fastnbt::to_bytes(&level).unwrap()).unwrap();
        std::fs::write(server.join("world/level.dat"), gz.finish().unwrap()).unwrap();
    }

    async fn running(name: &str) -> (Arc<AppState>, PathBuf, tokio::sync::MutexGuard<'static, ()>) {
        let (state, server, _, guard) = instance(name).await;
        write_level(&server);
        std::fs::create_dir_all(server.join("mods")).unwrap();
        std::fs::write(server.join("mods/a.jar"), "a").unwrap();
        start_instance(state.clone(), "a").await.unwrap();
        wait_for(&state, InstanceStatus::Running).await;
        (state, server, guard)
    }

    async fn back_up(state: &Arc<AppState>) -> (BackupInfo, Option<u64>) {
        backup::create_regular(state, "a", true).await.unwrap()
    }

    fn health(filename: &str) -> Health {
        backup::list_backups("a").into_iter().find(|b| b.filename == filename).unwrap().health.unwrap()
    }

    fn reason(filename: &str) -> String {
        match health(filename) { Health::Unverified { reason } => reason, other => panic!("{other:?}") }
    }

    #[tokio::test]
    async fn backup_of_a_healthy_server_is_verified() {
        let (state, _, _guard) = running("v-good").await;
        let (info, run) = back_up(&state).await;
        check_backup(&state, "a", &info, run, &QUICK).await;
        assert_eq!(health(&info.filename), Health::Verified);

        // Also when it was stopped normally first
        stop_instance(state.clone(), "a").await.unwrap();
        wait_for(&state, InstanceStatus::Stopped).await;
        let (info, run) = back_up(&state).await;
        assert_eq!(run, None);
        check_backup(&state, "a", &info, run, &QUICK).await;
        assert_eq!(health(&info.filename), Health::Verified);
    }

    #[tokio::test]
    async fn crash_after_the_backup_fails_it() {
        let (state, server, _, _guard) = instance("v-crash").await;
        write_level(&server);
        std::fs::write(server.join("run.sh"), "echo 'Done (1s)! For help, type \"help\"'\nwhile read l; do case \"$l\" in die) exit 1;; save-all*) echo 'Saved the game';; esac; done\n").unwrap();
        state.instances.write().await.get_mut("a").unwrap().config.restart = None;
        start_instance(state.clone(), "a").await.unwrap();
        wait_for(&state, InstanceStatus::Running).await;
        let mut events = state.log_tx.subscribe();
        let (info, run) = back_up(&state).await;
        crate::instance::send_command(state.clone(), "a", "die".into()).await.unwrap();
        check_backup(&state, "a", &info, run, &QUICK).await;
        assert!(reason(&info.filename).contains("crashed"));
        let mut is_warned = false;
        while let Ok(event) = events.try_recv() {
            is_warned |= matches!(event, WsEvent::BackupWarning { .. });
        }
        assert!(is_warned);
    }

    #[tokio::test]
    async fn crash_loops_and_untried_mods_are_not_verified() {
        let (state, server, _guard) = running("v-loop").await;
        std::fs::write(server.join("mods/b.jar"), "added while running").unwrap();
        let (info, run) = back_up(&state).await;
        check_backup(&state, "a", &info, run, &QUICK).await;
        assert!(reason(&info.filename).contains("mods"));

        std::fs::remove_file(server.join("mods/b.jar")).unwrap();
        for _ in 0..3 {
            state.metrics_db.record_event("a", Utc::now().timestamp() - 3600, "crashed");
        }
        let (info, run) = back_up(&state).await;
        check_backup(&state, "a", &info, run, &QUICK).await;
        assert!(reason(&info.filename).contains("3 times"));
    }

    #[tokio::test]
    async fn damaged_or_incomplete_archives_are_found() {
        let (state, server, _, _guard) = instance("v-archive").await;
        let bad_world = back_up(&state).await.0;
        let path = |info: &BackupInfo| backup::backup_path("a", &info.filename).unwrap();
        assert!(check_archive(&path(&bad_world), false).unwrap_err().contains("no readable world"));

        write_level(&server);
        // Random data, so the damage below lands in stored bytes that only the checksum covers
        let mut seed = 1u64;
        let noise: Vec<u8> = (0..1_000_000).map(|_| { seed ^= seed << 13; seed ^= seed >> 7; seed ^= seed << 17; seed as u8 }).collect();
        std::fs::write(server.join("world/region.mca"), noise).unwrap();
        let good = back_up(&state).await.0;
        check_archive(&path(&good), false).unwrap();
        let mut bytes = std::fs::read(path(&good)).unwrap();
        let middle = bytes.len() / 2;
        bytes[middle] ^= 0xff;
        std::fs::write(path(&good), &bytes).unwrap();
        assert!(check_archive(&path(&good), false).unwrap_err().contains("damaged"));
    }

    #[tokio::test]
    async fn rotation_never_removes_the_last_working_backup() {
        let (state, _, _, _guard) = instance("v-keep").await;
        state.instances.write().await.get_mut("a").unwrap().config.backup =
            Some(crate::config::BackupConfig { keep_count: 2, ..Default::default() });
        let good = back_up(&state).await.0;
        backup::set_health(&state, "a", &good.filename, Health::Verified);
        for _ in 0..4 {
            let bad = back_up(&state).await.0;
            backup::set_health(&state, "a", &bad.filename, Health::Unverified { reason: "crashed".into() });
        }
        let left = backup::list_backups("a");
        assert_eq!(left.len(), 3);
        assert!(left.iter().any(|b| b.filename == good.filename));
    }

    #[test]
    fn warns_when_working_backups_stop() {
        let make = |days_ago: i64, health| BackupInfo {
            filename: String::new(), size_bytes: 0, created_at: 100 * DAY_SECS - days_ago * DAY_SECS,
            label: None, pinned: false, world_only: None, scheduled: true, health, is_uploaded: false,
        };
        let now = 100 * DAY_SECS;
        let bad = || Some(Health::Unverified { reason: String::new() });
        let daily = max_age("0 3 * * *");
        assert_eq!(daily, 3 * DAY_SECS);
        assert!(max_age("0 3 * * 1") > 14 * DAY_SECS, "weekly");
        assert!(stale_message(&[make(0, bad()), make(2, Some(Health::Verified))], daily, now).is_none());
        assert!(stale_message(&[make(0, bad()), make(7, Some(Health::Verified))], daily, now).unwrap().contains("last backup"));
        assert!(stale_message(&[make(0, bad()), make(7, bad())], daily, now).unwrap().contains("None of"));
        assert!(stale_message(&[make(30, None)], daily, now).is_none(), "from before backups were checked");
    }
}
