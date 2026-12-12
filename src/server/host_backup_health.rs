//! Missed-backup monitoring for opted-in native host jobs.

use std::path::Path;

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
    fn overdue(&self, now: i64, hours: u32) -> bool {
        now.saturating_sub(self.last_backup.unwrap_or(self.monitored_since))
            >= i64::from(hours) * 3600
    }
}

fn read_health(path: &Path, job: &HostBackupJobConfig, now: i64) -> Result<Option<Health>, Error> {
    let saved: Option<Health> = proxmox_sys::fs::file_read_optional_string(path)?
        .map(|data| serde_json::from_str(&data))
        .transpose()?;
    Ok(saved.filter(|saved| saved.job == *job && saved.monitored_since <= now))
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

    let base = run_host_dir(&job.host);
    let path = base.join(format!("health-{}.json", job.id));
    let (previous, mut health, candidates) = {
        let _lock = host_run_lock(&job.host)?;
        let previous = read_health(&path, job, now)?;
        let mut candidates = Vec::new();
        if let Some(time) = previous.as_ref().and_then(|state| state.last_backup) {
            candidates.push(time);
        }
        for entry in std::fs::read_dir(base.join("history"))? {
            let entry = entry?;
            let path = entry.path();
            if path.extension().is_none_or(|extension| extension != "json") {
                continue;
            }
            let record = read_run_history(&path)?;
            if !record.cancelled && record.result.success && record.command.matches_job(job) {
                candidates.push(record.command.backup_time);
            }
        }
        candidates.sort_unstable_by(|a, b| b.cmp(a));
        candidates.dedup();
        let health = Health {
            job: job.clone(),
            monitored_since: previous.as_ref().map_or(now, |state| state.monitored_since),
            last_backup: None,
            alerted: previous.as_ref().is_some_and(|state| state.alerted),
        };
        (previous, health, candidates)
    };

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
            if crate::tools::read_backup_index(&snapshot)?.is_some() {
                health.last_backup = Some(time);
                break;
            }
        }
    }

    let _lock = host_run_lock(&job.host)?;
    if health.overdue(now, hours) {
        if !health.alerted {
            crate::server::notifications::send_host_backup_overdue(job, hours, health.last_backup)?;
            health.alerted = true;
        }
    } else {
        health.alerted = false;
    }
    if previous.as_ref() != Some(&health) {
        write_run_json(&path, &health)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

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
