use std::io;
use std::mem::{MaybeUninit, size_of, size_of_val};
use std::ptr;

use libc::{pid_t, proc_bsdinfo};
use tracing::warn;

use super::darwin_matches;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) struct Identity {
    pid: pid_t,
    group: u32,
    start: (u64, u64),
}
pub(crate) type Survivors = std::collections::HashSet<Identity>;

tokio::task_local! {
    static JOB: (String, std::cell::RefCell<Survivors>);
}

/// Each job has its own ledger. Never use workflow-provided IDs as lookup
/// keys into another runner's state.
pub(crate) async fn track_job<F: Future>(id: &str, body: F) -> (F::Output, Survivors) {
    JOB.scope((super::tracking_id(id), Default::default()), async {
        let result = body.await;
        (result, JOB.with(|(_, ledger)| ledger.take()))
    })
    .await
}

pub(crate) fn step_group(
    pid: Option<u32>,
    env: &std::collections::HashMap<String, String>,
) -> Option<u32> {
    let tag = env.get(super::TRACKING_ID_ENV)?;
    let group = pid.filter(|&id| {
        id > 1
            && JOB
                .try_with(|(expected, _)| expected == tag)
                .unwrap_or(false)
    })?;
    if let Some(leader) = owned_process(group as pid_t).filter(|p| p.group == group) {
        JOB.with(|(_, ledger)| ledger.borrow_mut().insert(leader));
    }
    Some(group)
}

/// Capture individual survivors immediately after wait, before draining the
/// pipes. Never signal a saved process group number at job teardown.
pub(crate) fn remember_survivors(group: u32) {
    const PROC_PGRP_ONLY: u32 = 2;
    let mut pids = vec![0i32; 32];
    loop {
        let capacity = size_of_val(pids.as_slice()) as i32;
        // SAFETY: proc_listpids writes at most capacity bytes into the PID array.
        let bytes = unsafe {
            libc::proc_listpids(PROC_PGRP_ONLY, group, pids.as_mut_ptr().cast(), capacity)
        };
        if bytes <= 0 {
            return;
        }
        if bytes < capacity || pids.len() >= 65536 {
            pids.truncate(bytes as usize / size_of::<pid_t>());
            break;
        }
        pids.resize(pids.len() * 2, 0);
    }
    // The leader was reaped. A live leader here indicates group reuse.
    if pids.contains(&(group as pid_t)) {
        return;
    }
    let identities = pids
        .into_iter()
        .filter(|&pid| pid > 1)
        .filter_map(owned_process)
        .filter(|identity| identity.group == group);
    let _ = JOB.try_with(|(_, ledger)| ledger.borrow_mut().extend(identities));
}

fn matches_job(identity: Identity, marker: &str, args: &mut [u8], survivors: &Survivors) -> bool {
    let Some(raw) = arguments(identity.pid, args) else {
        return false;
    };
    darwin_matches(raw, marker, survivors.contains(&identity))
}

pub(super) fn sweep(marker: &str, survivors: Survivors) -> io::Result<()> {
    // SAFETY: sysconf takes a constant and has no pointer arguments.
    let capacity = unsafe { libc::sysconf(libc::_SC_ARG_MAX) };
    if capacity <= 0 {
        return Err(io::Error::other("cannot determine argument buffer size"));
    }
    let mut args = vec![0u8; capacity as usize];
    let mut pending = Vec::new();
    for pid in processes()? {
        if pid <= 1 || pid == std::process::id() as pid_t {
            continue;
        }
        let Some(identity) = owned_process(pid) else {
            continue;
        };
        // A candidate can exit while its arguments are being read. Check ownership
        // and birth time again immediately before signalling the individual PID.
        if !matches_job(identity, marker, &mut args, &survivors)
            || owned_process(pid) != Some(identity)
        {
            continue;
        }
        if signal(pid, libc::SIGTERM) {
            pending.push(identity);
        }
    }
    if !pending.is_empty() {
        // One grace period for the entire sweep, on the blocking pool.
        std::thread::sleep(std::time::Duration::from_millis(500));
        for identity in pending {
            let pid = identity.pid;
            if matches_job(identity, marker, &mut args, &survivors)
                && owned_process(pid) == Some(identity)
            {
                signal(pid, libc::SIGKILL);
            }
        }
    }
    Ok(())
}

fn signal(pid: pid_t, sig: libc::c_int) -> bool {
    // SAFETY: callers supply a positive, non-system PID verified above.
    if unsafe { libc::kill(pid, sig) } == 0 {
        return true;
    }
    let error = io::Error::last_os_error();
    if error.raw_os_error() != Some(libc::ESRCH) {
        warn!(pid, %error, "failed to signal orphaned job process");
    }
    false
}

fn processes() -> io::Result<Vec<pid_t>> {
    // SAFETY: a null buffer requests a count, in PIDs rather than bytes.
    let count = unsafe { libc::proc_listallpids(ptr::null_mut(), 0) };
    if count <= 0 {
        return Err(io::Error::last_os_error());
    }
    let mut pids = vec![0; count as usize + 64];
    // SAFETY: the buffer is writable for the supplied byte count.
    let n = unsafe {
        libc::proc_listallpids(
            pids.as_mut_ptr().cast(),
            size_of_val(pids.as_slice()) as i32,
        )
    };
    if n <= 0 {
        return Err(io::Error::last_os_error());
    }
    pids.truncate(n as usize);
    Ok(pids)
}

fn owned_process(pid: pid_t) -> Option<Identity> {
    let mut info = MaybeUninit::<proc_bsdinfo>::uninit();
    let size = size_of::<proc_bsdinfo>() as i32;
    // SAFETY: BSD info writes at most size bytes to the matching struct.
    let n = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    if n != size {
        return None;
    }
    // SAFETY: proc_pidinfo returned the full struct. geteuid has no preconditions.
    let (info, uid) = unsafe { (info.assume_init(), libc::geteuid()) };
    (info.pbi_uid == uid && info.pbi_pid == pid as u32).then_some(Identity {
        pid,
        group: info.pbi_pgid,
        start: (info.pbi_start_tvsec, info.pbi_start_tvusec),
    })
}

fn arguments(pid: pid_t, args: &mut [u8]) -> Option<&[u8]> {
    let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
    let mut len = args.len();
    // SAFETY: mib and args have the lengths passed to sysctl. No new value is supplied.
    let status = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            mib.len() as u32,
            args.as_mut_ptr().cast(),
            &mut len,
            ptr::null_mut(),
            0,
        )
    };
    if status != 0 {
        return None;
    }
    args.get(..len)
}
