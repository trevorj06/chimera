//! Background processes a host-mode job leaves behind (`./server &`, `nohup ...`)
//! would otherwise keep running as the daemon's user, through every later job.
//! Like the official runner, every step inherits a per-job `RUNNER_TRACKING_ID`,
//! and whatever still carries it when the job ends is killed. Overriding the
//! variable opts a step out. macOS can hide platform binaries' environments,
//! so a child that needs to outlive a tracked step must also leave its group.

#[cfg(any(test, not(target_os = "macos")))]
use std::path::Path;

#[cfg(target_os = "macos")]
mod darwin;
#[cfg(target_os = "macos")]
pub(crate) use darwin::{remember_survivors, step_group, track_job};

#[cfg(not(target_os = "macos"))]
use tracing::info;
use tracing::warn;

pub const TRACKING_ID_ENV: &str = "RUNNER_TRACKING_ID";

pub fn tracking_id(job_id: &str) -> String {
    format!("chimera_{job_id}")
}

/// Kills every process still tagged with the job's tracking ID.
pub async fn kill_orphans(job_id: &str, #[cfg(target_os = "macos")] survivors: darwin::Survivors) {
    let tracking_id = tracking_id(job_id);
    if let Err(e) = tokio::task::spawn_blocking(move || {
        sweep(
            &tracking_id,
            #[cfg(target_os = "macos")]
            survivors,
        )
    })
    .await
    {
        warn!(error = %e, "scanning for orphaned job processes panicked");
    }
}

#[cfg(target_os = "macos")]
fn sweep(id: &str, survivors: darwin::Survivors) {
    if let Err(e) = darwin::sweep(&format!("{TRACKING_ID_ENV}={id}"), survivors) {
        warn!(error = %e, "could not inspect macOS job processes");
    }
}

#[cfg(not(target_os = "macos"))]
fn sweep(tracking_id: &str) {
    let pids = tracked_pids(Path::new("/proc"), tracking_id);
    for &pid in &pids {
        // SAFETY: kill(2) only sends a signal and has no memory-safety requirements.
        let ret = unsafe { libc::kill(pid, libc::SIGKILL) };
        if ret != 0 {
            warn!(pid, error = %std::io::Error::last_os_error(), "failed to kill orphaned job process");
        }
    }
    if !pids.is_empty() {
        info!(count = pids.len(), "killed orphaned job processes");
    }
}

/// PIDs under `proc_dir` whose environment carries `RUNNER_TRACKING_ID=<tracking_id>`.
/// Processes whose environment can't be read (gone, or another user's) are skipped.
#[cfg(any(test, not(target_os = "macos")))]
fn tracked_pids(proc_dir: &Path, tracking_id: &str) -> Vec<libc::pid_t> {
    let Ok(entries) = std::fs::read_dir(proc_dir) else {
        return Vec::new();
    };
    let marker = format!("{TRACKING_ID_ENV}={tracking_id}");

    entries
        .flatten()
        .filter_map(|entry| {
            let pid = entry.file_name().to_str()?.parse::<libc::pid_t>().ok()?;
            let environ = std::fs::read(entry.path().join("environ")).ok()?;
            environ_contains(&environ, &marker).then_some(pid)
        })
        .filter(|&pid| pid != std::process::id() as libc::pid_t)
        .collect()
}

/// Darwin returns argc, a padded executable path, argv, then the environment.
/// Skip argv even when a command argument looks exactly like a tracking tag.
#[cfg(any(test, target_os = "macos"))]
fn darwin_environment(bytes: &[u8]) -> Option<&[u8]> {
    let (count, rest) = bytes.split_at_checked(4)?;
    let argc = i32::from_ne_bytes(count.try_into().ok()?);
    if argc <= 0 {
        return None;
    }
    let path_end = rest.iter().position(|&b| b == 0)?;
    let args = &rest[path_end..];
    let mut cursor = &args[args.iter().position(|&b| b != 0)?..];
    for _ in 0..argc {
        let end = cursor.iter().position(|&b| b == 0)?;
        cursor = &cursor[end + 1..];
    }
    // Do not treat a truncated final value as a complete tag or inspect
    // extra strings after the environment terminator.
    if cursor.is_empty() {
        return Some(cursor);
    }
    let end = cursor
        .windows(2)
        .position(|w| w == [0, 0])
        .or_else(|| cursor.iter().rposition(|&b| b == 0))?;
    Some(&cursor[..=end])
}

/// A readable environment always takes precedence over group membership.
/// Only accept a hidden environment after a complete argv, never a parse error.
#[cfg(any(test, target_os = "macos"))]
fn darwin_matches(raw: &[u8], marker: &str, recorded: bool) -> bool {
    match darwin_environment(raw) {
        Some([] | [0]) => recorded,
        Some(env) => environ_contains(env, marker),
        None => false,
    }
}

/// Match complete NUL-delimited environment entries.
fn environ_contains(environ: &[u8], entry: &str) -> bool {
    environ
        .split(|&byte| byte == 0)
        .any(|candidate| candidate == entry.as_bytes())
}

#[cfg(test)]
#[path = "orphans_test.rs"]
mod orphans_test;
