//! Missed-backup monitoring for opted-in native host jobs.

use std::path::{Path, PathBuf};

use anyhow::Error;
use pbs_api_types::{BackupNamespace, BackupType, Operation};
use pbs_datastore::DataStore;
use pbsx_api_types::HostBackupJobConfig;
use serde::{Deserialize, Serialize};

use super::{host_run_lock, read_run_history, run_host_dir, write_run_json};

#[derive(Deserialize, Serialize, PartialEq)]
struct Health {
    job: HostBackupJobConfig,
    monitored_since: i64,
    last_backup: Option<i64>,
    alerted: bool,
}

impl Health {
    fn record_available(&mut self, time: i64) {
        // Pruning the last snapshot must never make an overdue job healthy.
        self.monitored_since = self.monitored_since.min(time);
        self.last_backup = Some(time);
    }

    fn applies_to(&self, job: &HostBackupJobConfig, now: i64) -> bool {
        // Administrative edits must not restart the grace period or re-arm an alert.
        let mut saved = self.job.clone();
        saved.comment.clone_from(&job.comment);
        saved.schedule.clone_from(&job.schedule);
        saved.max_backup_age_hours = job.max_backup_age_hours;
        saved == *job && self.monitored_since <= now
    }

    fn overdue(&self, now: i64, hours: u32) -> bool {
        now.saturating_sub(self.last_backup.unwrap_or(self.monitored_since))
            >= i64::from(hours) * 3600
    }
}

fn read_health(path: &Path, job: &HostBackupJobConfig, now: i64) -> Result<Option<Health>, Error> {
    let saved: Option<Health> = proxmox_sys::fs::file_read_optional_string(path)?
        .map(|data| serde_json::from_str(&data))
        .transpose()?;
    Ok(saved.filter(|saved| saved.applies_to(job, now)))
}

fn health_path(job: &HostBackupJobConfig) -> PathBuf {
    run_host_dir(&job.host).join(format!("health-{}.json", job.id))
}

/// Called while holding the job configuration lock.
pub fn reset(job: &HostBackupJobConfig) {
    // A stale monitor cache must not interrupt ACL updates after a config save.
    if let Err(err) = std::fs::remove_file(health_path(job)) {
        if err.kind() != std::io::ErrorKind::NotFound {
            log::warn!("Could not clear backup health for {}: {err}", job.id);
        }
    }
}

fn successful_runs(job: &HostBackupJobConfig) -> Result<Vec<i64>, Error> {
    let mut times = Vec::new();
    for entry in std::fs::read_dir(run_host_dir(&job.host).join("history"))? {
        let path = entry?.path();
        if path.extension().is_none_or(|extension| extension != "json") {
            continue;
        }
        let record = match read_run_history(&path) {
            Ok(record) => record,
            Err(err) => {
                log::warn!(
                    "Ignoring unreadable host backup history '{}': {err:#}",
                    path.display()
                );
                continue;
            }
        };
        if !record.cancelled && record.result.success && record.command.matches_job(job) {
            times.push(record.command.backup_time);
        }
    }
    times.sort_unstable_by(|a, b| b.cmp(a));
    times.dedup();
    Ok(times)
}

pub fn check(job: &HostBackupJobConfig, now: i64) -> Result<(), Error> {
    let Some(hours) = job.max_backup_age_hours.filter(|_| job.enable) else {
        return Ok(());
    };
    let _maintenance = pbs_config::maintenance::lock_host_dispatch()?;
    let (hosts, _) = pbs_config::host::config()?;
    let host: pbsx_api_types::HostConfig = hosts.lookup("host", &job.host)?;
    if !host.enable {
        return Ok(());
    }

    let path = health_path(job);
    let (previous, mut health, runs) = {
        let _lock = host_run_lock(&job.host)?;
        let previous = read_health(&path, job, now)?;
        let runs = successful_runs(job)?;
        let health = Health {
            job: job.clone(),
            monitored_since: previous.as_ref().map_or(now, |state| {
                state.monitored_since.min(state.last_backup.unwrap_or(now))
            }),
            last_backup: None,
            alerted: previous.as_ref().is_some_and(|state| state.alerted),
        };
        (previous, health, runs)
    };

    let mut candidates = runs.clone();
    if let Some(time) = previous.as_ref().and_then(|state| state.last_backup) {
        candidates.push(time);
        candidates.sort_unstable_by(|a, b| b.cmp(a));
        candidates.dedup();
    }
    // History distinguishes jobs sharing a group. Check the actual manifest so
    // a pruned or incomplete snapshot cannot reset the alert.
    if !candidates.is_empty() {
        let datastore =
            DataStore::lookup_datastore(crate::tools::lookup_with(&job.store, Operation::Read))?;
        let ns = job.ns.clone().unwrap_or_else(BackupNamespace::root);
        for time in candidates {
            let snapshot = datastore.backup_dir_from_parts(
                ns.clone(),
                BackupType::Host,
                job.backup_id(),
                time,
            )?;
            match crate::tools::read_backup_index(&snapshot) {
                Ok(Some(_)) => {
                    health.record_available(time);
                    break;
                }
                Ok(None) => continue,
                Err(err) => log::warn!(
                    "Cannot read snapshot for host backup job {} at {time}: {err:#}",
                    job.id
                ),
            }
        }
    }

    let overdue = health.overdue(now, hours);
    if !overdue {
        health.alerted = false;
    }
    if previous.as_ref() == Some(&health) && (!overdue || health.alerted) {
        return Ok(());
    }

    // Manifest reads can block. Revalidate before committing results so a
    // concurrent edit, completion or overlapping scheduler cannot send stale alerts.
    let _jobs = pbs_config::open_backup_lockfile(
        pbs_config::host_backup::HOST_BACKUP_CFG_LOCKFILE,
        None,
        false,
    )?;
    let (jobs, _) = pbs_config::host_backup::config()?;
    if !jobs.sections.contains_key(&job.id)
        || jobs.lookup::<HostBackupJobConfig>("host-backup", &job.id)? != *job
    {
        return Ok(());
    }
    let _hosts =
        pbs_config::open_backup_lockfile(pbs_config::host::HOST_CFG_LOCKFILE, None, false)?;
    let (hosts, _) = pbs_config::host::config()?;
    if !hosts.sections.contains_key(&job.host)
        || !hosts
            .lookup::<pbsx_api_types::HostConfig>("host", &job.host)?
            .enable
    {
        return Ok(());
    }
    let _lock = host_run_lock(&job.host)?;
    if read_health(&path, job, now)? != previous {
        return Ok(());
    }
    if overdue && !health.alerted {
        if successful_runs(job)? != runs {
            return Ok(());
        }
        crate::server::notifications::send_host_backup_overdue(job, hours, health.last_backup)?;
        health.alerted = true;
    }
    write_run_json(&path, &health)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn administrative_edits_preserve_monitoring_but_source_edits_do_not() -> Result<(), Error> {
        let mut job: HostBackupJobConfig = serde_json::from_value(serde_json::json!({
            "id": "test-job", "host": "test-host", "store": "store", "sources": ["/data"],
            "max-backup-age-hours": 1
        }))?;
        let mut state = Health {
            job: job.clone(),
            monitored_since: 8000,
            last_backup: None,
            alerted: true,
        };
        job.comment = Some("renamed".into());
        job.schedule = Some("daily".into());
        job.max_backup_age_hours = Some(2);
        assert!(state.applies_to(&job, 8001));
        state.record_available(100);
        assert!(state.overdue(8001, 2));
        state.last_backup = None;
        assert!(state.overdue(8001, 2));
        job.sources.push("/more".into());
        assert!(!state.applies_to(&job, 8001));
        Ok(())
    }

    #[test]
    fn overdue_uses_the_backup_timestamp_or_the_first_monitoring_time() -> Result<(), Error> {
        let job = serde_json::from_value(serde_json::json!({
            "id": "test-job", "host": "test-host", "store": "store", "sources": ["/data"]
        }))?;
        let mut state = Health {
            job,
            monitored_since: 100,
            last_backup: None,
            alerted: false,
        };
        assert!(!state.overdue(3699, 1));
        assert!(state.overdue(3700, 1));
        state.last_backup = Some(3700);
        assert!(!state.overdue(3701, 1));
        assert!(state.overdue(7300, 1));
        Ok(())
    }
}
