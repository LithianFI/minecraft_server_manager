use std::collections::HashMap;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Local, TimeZone};
use cron::Schedule;
use tokio::task::JoinHandle;

use crate::instance;
use crate::state::{AppState, InstanceStatus};

const CHECK_INTERVAL: Duration = Duration::from_secs(1);
const MAX_WARNING_SECS: u64 = 24 * 3600;

pub fn start_restart_schedulers(state: Arc<AppState>) {
    tokio::spawn(run_restart_scheduler(state));
}

/// Re-reads every instance's restart settings on each tick, so changes and new instances
/// take effect without restarting MSM.
async fn run_restart_scheduler(state: Arc<AppState>) {
    // Parsed schedules, so an invalid one is only warned about once
    let mut parsed: HashMap<String, Option<Schedule>> = HashMap::new();
    let mut countdowns: HashMap<String, JoinHandle<()>> = HashMap::new();
    // Schedules are in the computer's local time
    let mut last_check = Local::now();

    loop {
        tokio::time::sleep(CHECK_INTERVAL).await;
        let now = Local::now();
        countdowns.retain(|_, task| !task.is_finished());

        for (instance_id, schedule_str, warning_secs) in running_with_schedule(&state).await {
            let schedule = parsed.entry(schedule_str.clone()).or_insert_with(|| {
                Schedule::from_str(&normalize_cron(&schedule_str))
                    .inspect_err(|e| {
                        tracing::warn!("Invalid restart schedule for '{}': '{}' — {}", instance_id, schedule_str, e)
                    })
                    .ok()
            });
            let warning = chrono::Duration::seconds(warning_secs.min(MAX_WARNING_SECS) as i64);
            let Some(restart_at) = schedule.as_ref().and_then(|s| countdown_due(s, last_check, now, warning)) else {
                continue;
            };
            if !countdowns.contains_key(&instance_id) {
                let task = tokio::spawn(count_down_and_restart(state.clone(), instance_id.clone(), schedule_str, restart_at));
                countdowns.insert(instance_id, task);
            }
        }
        last_check = now;
    }
}

/// (instance, schedule, warning seconds) of every running instance that has a restart schedule.
async fn running_with_schedule(state: &AppState) -> Vec<(String, String, u64)> {
    let instances = state.instances.read().await;
    instances
        .values()
        .filter(|inst| inst.status == InstanceStatus::Running)
        .filter_map(|inst| {
            let restart = inst.config.restart.as_ref()?;
            Some((inst.id.clone(), restart.schedule.clone()?, restart.warning_secs))
        })
        .collect()
}

/// The restart whose countdown should have begun between the last check and now.
fn countdown_due<Tz: TimeZone>(
    schedule: &Schedule,
    last_check: DateTime<Tz>,
    now: DateTime<Tz>,
    warning: chrono::Duration,
) -> Option<DateTime<Tz>> {
    schedule.after(&(last_check + warning)).next().filter(|at| *at <= now + warning)
}

async fn count_down_and_restart(state: Arc<AppState>, instance_id: String, schedule: String, restart_at: DateTime<Local>) {
    // Rounded up, so a 300 s warning noticed a moment late still announces "5 minutes"
    let remaining_ms = (restart_at - Local::now()).num_milliseconds().max(0) as u64;
    send_countdown(&state, &instance_id, remaining_ms.div_ceil(1000)).await;

    let is_still_wanted = running_with_schedule(&state).await.iter().any(|(id, s, _)| *id == instance_id && *s == schedule);
    if !is_still_wanted {
        say(&state, &instance_id, "Restart cancelled.").await;
        return;
    }
    say(&state, &instance_id, "Server is restarting now. See you soon!").await;
    tracing::info!("Scheduled restart firing for '{}'", instance_id);
    do_restart(&state, &instance_id).await;
}

/// Sleeps through countdown milestones, sending in-game warnings via `say`.
/// Called with `total_secs` = seconds remaining until restart.
async fn send_countdown(state: &AppState, instance_id: &str, total_secs: u64) {
    // (seconds_before_restart, human label) — descending order
    const MILESTONES: &[(u64, &str)] = &[
        (300, "5 minutes"),
        (60,  "1 minute"),
        (30,  "30 seconds"),
        (10,  "10 seconds"),
    ];

    let mut slept = 0u64;

    for &(secs_before, label) in MILESTONES {
        if total_secs < secs_before {
            continue; // milestone is outside our warning window
        }
        let fire_at = total_secs - secs_before; // seconds from start
        tokio::time::sleep(Duration::from_secs(fire_at - slept)).await;
        slept = fire_at;
        say(state, instance_id, &format!("Server restarting in {}.", label)).await;
    }

    // Sleep to T-0
    let remaining = total_secs.saturating_sub(slept);
    if remaining > 0 {
        tokio::time::sleep(Duration::from_secs(remaining)).await;
    }
}

async fn say(state: &AppState, instance_id: &str, message: &str) {
    let processes = state.processes.lock().await;
    if let Some(handle) = processes.get(instance_id) {
        let _ = handle.stdin_tx.send(format!("say {}", message));
    }
}

async fn do_restart(state: &Arc<AppState>, instance_id: &str) {
    if let Err(e) = instance::stop_instance(state.clone(), instance_id).await {
        tracing::warn!("Scheduled restart: stop failed for '{}': {}", instance_id, e);
        return;
    }

    if !instance::wait_until_stopped(state, instance_id).await {
        tracing::warn!(
            "Scheduled restart: '{}' did not stop within {}s",
            instance_id,
            instance::STOP_TIMEOUT.as_secs()
        );
        return;
    }

    if let Err(e) = instance::start_instance(state.clone(), instance_id).await {
        tracing::error!("Scheduled restart: start failed for '{}': {}", instance_id, e);
    }
}

fn normalize_cron(schedule: &str) -> String {
    let fields: Vec<&str> = schedule.split_whitespace().collect();
    if fields.len() == 5 { format!("0 {}", schedule) } else { schedule.to_string() }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;

    #[test]
    fn countdown_begins_once_at_the_warning_time() {
        let schedule = Schedule::from_str(&normalize_cron("0 4 * * *")).unwrap();
        let at = |h, m, s| Utc.with_ymd_and_hms(2026, 12, 30, h, m, s).unwrap();
        let warning = chrono::Duration::seconds(300);
        let due = |from, to| countdown_due(&schedule, from, to, warning);
        assert_eq!(due(at(3, 54, 58), at(3, 54, 59)), None, "too early");
        assert_eq!(due(at(3, 54, 59), at(3, 55, 0)), Some(at(4, 0, 0)));
        assert_eq!(due(at(3, 55, 0), at(3, 55, 1)), None, "only once");
        assert_eq!(countdown_due(&schedule, at(3, 59, 59), at(4, 0, 0), chrono::Duration::zero()), Some(at(4, 0, 0)));
    }
}
