use std::io;
use std::mem::{MaybeUninit, size_of, size_of_val};
use std::ptr;

use libc::{pid_t, proc_bsdinfo};
use tracing::warn;

use super::{darwin_environment, environ_contains};

pub(super) fn sweep(marker: &str) -> io::Result<()> {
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
        let Some(start) = owned_process_start(pid) else {
            continue;
        };
        let Some(env) = environment(pid, &mut args) else {
            continue;
        };
        // A candidate can exit while its arguments are being read. Check ownership
        // and birth time again immediately before signalling the individual PID.
        if !environ_contains(env, marker) || owned_process_start(pid) != Some(start) {
            continue;
        }
        if signal(pid, libc::SIGTERM) {
            pending.push((pid, start));
        }
    }
    if !pending.is_empty() {
        // One grace period for the entire sweep, on the blocking pool.
        std::thread::sleep(std::time::Duration::from_millis(500));
        for (pid, start) in pending {
            if environment(pid, &mut args).is_some_and(|env| environ_contains(env, marker))
                && owned_process_start(pid) == Some(start)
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

fn owned_process_start(pid: pid_t) -> Option<(u64, u64)> {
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
    (info.pbi_uid == uid && info.pbi_pid == pid as u32)
        .then_some((info.pbi_start_tvsec, info.pbi_start_tvusec))
}

fn environment(pid: pid_t, args: &mut [u8]) -> Option<&[u8]> {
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
    darwin_environment(args.get(..len)?)
}
