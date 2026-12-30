//! Free disk space: refusing work that wouldn't fit, and warning before a disk is full.

use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde::Serialize;

use crate::config::data_dir;
use crate::state::{AppState, WsEvent};

const BYTES_PER_GB: u64 = 1 << 30;
/// Left free by backups and updates, so running servers can still save
const RESERVE_BYTES: u64 = 512 << 20;
const CHECK_EVERY: Duration = Duration::from_secs(600);

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Space {
    /// Tells disks apart
    pub disk: u64,
    pub free: u64,
    pub total: u64,
}

/// Swapped in tests
pub type SpaceReader = fn(&Path) -> Result<Space, String>;

/// The space on the disk that holds `path`, or will once it's created.
pub fn read_space(path: &Path) -> Result<Space, String> {
    let existing = path.ancestors().find(|p| p.exists()).ok_or_else(|| format!("{} doesn't exist", path.display()))?;
    let context = |e: std::io::Error| format!("Can't read the free space of {}: {}", existing.display(), e);
    let disk = existing.metadata().map_err(context)?.dev();
    let stats = rustix::fs::statvfs(existing).map_err(|e| context(e.into()))?;
    Ok(Space { disk, free: stats.f_bavail * stats.f_frsize, total: stats.f_blocks * stats.f_frsize })
}

/// Total size of the files in a folder; symlinks aren't followed.
pub fn dir_size(path: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(path) else { return 0 };
    entries
        .flatten()
        .map(|entry| match entry.metadata() {
            Ok(meta) if meta.is_dir() => dir_size(&entry.path()),
            Ok(meta) if meta.is_file() => meta.len(),
            _ => 0,
        })
        .sum()
}

pub fn format_size(bytes: u64) -> String {
    if bytes >= BYTES_PER_GB {
        format!("{:.1} GB", bytes as f64 / BYTES_PER_GB as f64)
    } else {
        format!("{} MB", bytes.div_ceil(1 << 20))
    }
}

/// Fails when a disk can't take all the bytes going to it. A disk that can't be read doesn't
/// block anything.
pub fn ensure_fits(read: SpaceReader, purpose: &str, needs: &[(&Path, u64)]) -> Result<(), String> {
    let mut disks: Vec<(Space, u64)> = Vec::new();
    for (path, bytes) in needs {
        let space = match read(path) {
            Ok(space) => space,
            Err(e) => {
                tracing::warn!("{}", e);
                continue;
            }
        };
        match disks.iter_mut().find(|(known, _)| known.disk == space.disk) {
            Some((_, needed)) => *needed += bytes,
            None => disks.push((space, *bytes)),
        }
    }
    match disks.iter().find(|(space, needed)| needed + RESERVE_BYTES > space.free) {
        Some((space, needed)) => Err(format!(
            "Not enough disk space for {}: it needs about {}, but only {} is free. Delete old backups or other files first.",
            purpose, format_size(needed + RESERVE_BYTES), format_size(space.free)
        )),
        None => Ok(()),
    }
}

// ── Low-disk alerts ───────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct LowDisk {
    #[serde(skip)]
    disk: u64,
    /// A folder on that disk
    pub path: PathBuf,
    pub free_bytes: u64,
    pub total_bytes: u64,
}

pub fn start_monitor(state: Arc<AppState>) {
    let alert_below_gb = state.global_config.disk.clone().unwrap_or_default().alert_below_gb;
    if alert_below_gb == 0 {
        return;
    }
    tokio::spawn(async move {
        loop {
            check_disks(&state, alert_below_gb.saturating_mul(BYTES_PER_GB)).await;
            tokio::time::sleep(CHECK_EVERY).await;
        }
    });
}

async fn check_disks(state: &AppState, alert_below: u64) {
    let mut paths = vec![data_dir()];
    paths.extend(state.instances.read().await.values().map(|i| i.config.server.path.clone()));
    let before = state.low_disks.read().await.clone();
    let low = find_low(state.disk_space, &paths, alert_below, &before);
    if low == before {
        return;
    }
    *state.low_disks.write().await = low.clone();
    for disk in low.iter().filter(|d| !before.iter().any(|b| b.disk == d.disk)) {
        tracing::warn!("Low disk space at {}: {} free", disk.path.display(), format_size(disk.free_bytes));
        let _ = state.log_tx.send(WsEvent::DiskLow { disk: disk.clone() });
    }
    let _ = state.log_tx.send(WsEvent::LowDisks { disks: low });
}

fn find_low(read: SpaceReader, paths: &[PathBuf], alert_below: u64, before: &[LowDisk]) -> Vec<LowDisk> {
    let mut seen = Vec::new();
    let mut low = Vec::new();
    for path in paths {
        let Ok(space) = read(path) else { continue };
        if seen.contains(&space.disk) {
            continue;
        }
        seen.push(space.disk);
        // A bit more has to be free to end an alert, or it would repeat around the limit
        let was_low = before.iter().any(|b| b.disk == space.disk);
        let limit = if was_low { alert_below.saturating_add(alert_below / 10) } else { alert_below };
        if space.free < limit {
            low.push(LowDisk { disk: space.disk, path: path.clone(), free_bytes: space.free, total_bytes: space.total });
        }
    }
    low
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    const GB: u64 = BYTES_PER_GB;

    pub(crate) fn plenty(_: &Path) -> Result<Space, String> {
        Ok(Space { disk: 1, free: 1000 * GB, total: 2000 * GB })
    }

    pub(crate) fn nearly_full(_: &Path) -> Result<Space, String> {
        Ok(Space { disk: 1, free: GB / 2, total: 100 * GB })
    }

    /// Paths starting with /b are on a second disk; both have 10 GB free.
    fn two_disks(path: &Path) -> Result<Space, String> {
        Ok(Space { disk: if path.starts_with("/b") { 2 } else { 1 }, free: 10 * GB, total: 100 * GB })
    }

    #[test]
    fn needs_on_the_same_disk_add_up() {
        let (a, a2, b) = (Path::new("/a"), Path::new("/a2"), Path::new("/b"));
        assert!(ensure_fits(two_disks, "x", &[(a, 6 * GB), (b, 6 * GB)]).is_ok());
        let error = ensure_fits(two_disks, "this update", &[(a, 6 * GB), (a2, 6 * GB)]).unwrap_err();
        assert!(error.contains("this update") && error.contains("12.5 GB") && error.contains("10.0 GB"), "{error}");
        assert!(ensure_fits(two_disks, "x", &[(a, 10 * GB)]).is_err(), "some space is always left");
        assert!(ensure_fits(|_| Err("unreadable".into()), "x", &[(a, 10 * GB)]).is_ok());
    }

    #[test]
    fn low_disks_are_listed_once_and_recover_with_a_margin() {
        let paths = ["/a", "/a2", "/b"].map(PathBuf::from);
        assert!(find_low(two_disks, &paths, 10 * GB, &[]).is_empty());
        let low = find_low(two_disks, &paths, 11 * GB, &[]);
        assert_eq!(low.iter().map(|d| d.path.to_str().unwrap()).collect::<Vec<_>>(), ["/a", "/b"]);
        assert_eq!(find_low(two_disks, &paths, 10 * GB, &low), low, "10 GB isn't enough to end the alert");
        assert!(find_low(two_disks, &paths, 9 * GB, &low).is_empty());
    }

    #[tokio::test]
    async fn an_alert_is_sent_once() {
        let (mut state, _) = crate::instance::tests::server("disk-alert", "");
        Arc::get_mut(&mut state).unwrap().disk_space = nearly_full;
        let mut events = state.log_tx.subscribe();
        check_disks(&state, 10 * GB).await;
        check_disks(&state, 10 * GB).await;
        assert!(matches!(events.try_recv(), Ok(WsEvent::DiskLow { .. })));
        assert!(matches!(events.try_recv(), Ok(WsEvent::LowDisks { disks }) if disks.len() == 1));
        assert!(events.try_recv().is_err());
    }

    #[test]
    fn reads_real_space_even_for_a_folder_to_be_created() {
        let dir = std::env::temp_dir();
        let space = read_space(&dir.join("msm-does-not/exist-yet")).unwrap();
        assert_eq!(space.disk, read_space(&dir).unwrap().disk);
        assert!(space.total >= space.free && space.total > 0);
    }
}
