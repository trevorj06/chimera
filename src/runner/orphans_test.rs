use std::path::Path;

use tempfile::TempDir;

use super::*;

fn fake_process(proc_dir: &Path, pid: &str, environ: &[&str]) {
    let dir = proc_dir.join(pid);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("environ"), environ.join("\0")).unwrap();
}

#[test]
fn finds_only_processes_tagged_with_the_job() {
    let proc_dir = TempDir::new().unwrap();
    fake_process(
        proc_dir.path(),
        "101",
        &["PATH=/bin", "RUNNER_TRACKING_ID=chimera_job-1"],
    );
    fake_process(
        proc_dir.path(),
        "102",
        &["RUNNER_TRACKING_ID=chimera_job-2"],
    );
    fake_process(proc_dir.path(), "103", &["RUNNER_TRACKING_ID="]);
    fake_process(
        proc_dir.path(),
        "self",
        &["RUNNER_TRACKING_ID=chimera_job-1"],
    );

    let pids = tracked_pids(proc_dir.path(), &tracking_id("job-1"));

    assert_eq!(pids, vec![101]);
}

#[test]
fn tag_must_match_a_whole_entry() {
    let environ = b"RUNNER_TRACKING_ID=chimera_job-10\0HOME=/root";

    assert!(!environ_contains(
        environ,
        "RUNNER_TRACKING_ID=chimera_job-1"
    ));
    assert!(environ_contains(
        environ,
        "RUNNER_TRACKING_ID=chimera_job-10"
    ));
}

#[test]
fn missing_proc_dir_yields_nothing() {
    let pids = tracked_pids(Path::new("/nonexistent/proc"), "chimera_job");

    assert!(pids.is_empty());
}

#[test]
fn darwin_skips_padding_and_arguments_including_fake_tags() {
    let mut data = 3_i32.to_ne_bytes().to_vec();
    data.extend_from_slice(
        b"/bin/test\0\0\0test\0\0RUNNER_TRACKING_ID=fake\0PATH=/bin\0RUNNER_TRACKING_ID=real\0",
    );
    let env = darwin_environment(&data).unwrap();
    assert!(environ_contains(env, "RUNNER_TRACKING_ID=real"));
    assert!(!environ_contains(env, "RUNNER_TRACKING_ID=fake"));
}

#[test]
fn darwin_rejects_truncated_argument_lists() {
    let mut data = 2_i32.to_ne_bytes().to_vec();
    data.extend_from_slice(b"/bin/test\0test\0incomplete");
    for len in 0..=data.len() {
        assert!(darwin_environment(&data[..len]).is_none());
    }
    assert!(darwin_environment(&(-1_i32).to_ne_bytes()).is_none());
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn macos_sweeps_only_the_matching_child() {
    use std::os::unix::process::CommandExt;
    let job = uuid::Uuid::new_v4().to_string();
    let child = |id: &str| {
        let mut command = std::process::Command::new("/bin/sleep");
        command
            .arg("30")
            .env(TRACKING_ID_ENV, tracking_id(id))
            .process_group(0);
        let mut command = tokio::process::Command::from(command);
        command.kill_on_drop(true).spawn().unwrap()
    };
    let mut matching = child(&job);
    let mut other = child(&format!("{job}-other"));
    let env = std::collections::HashMap::from([(TRACKING_ID_ENV.into(), tracking_id(&job))]);
    let (_, survivors) = track_job(&job, async {
        assert_eq!(step_group(matching.id(), &env), matching.id());
        assert!(step_group(other.id(), &std::collections::HashMap::new()).is_none());
    })
    .await;
    kill_orphans(&job, survivors).await;
    let status = tokio::time::timeout(std::time::Duration::from_secs(3), matching.wait())
        .await
        .unwrap()
        .unwrap();
    use std::os::unix::process::ExitStatusExt;
    assert_eq!(status.signal(), Some(libc::SIGTERM));
    assert!(other.try_wait().unwrap().is_none());
    other.kill().await.unwrap();
}

#[test]
fn darwin_skips_truncated_tags_and_trailing_metadata() {
    for tail in [
        b"OTHER=1\0RUNNER_TRACKING_ID=id".as_slice(),
        b"OTHER=1\0\0RUNNER_TRACKING_ID=id\0",
    ] {
        let mut args = 1_i32.to_ne_bytes().to_vec();
        args.extend_from_slice(b"/bin/test\0test\0");
        args.extend_from_slice(tail);
        assert!(!environ_contains(
            darwin_environment(&args).unwrap(),
            "RUNNER_TRACKING_ID=id"
        ));
    }
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn macos_sweeps_background_child_after_shell_exits() {
    let job = uuid::Uuid::new_v4().to_string();
    let env = std::collections::HashMap::from([(TRACKING_ID_ENV.into(), tracking_id(&job))]);
    let (pid, survivors) = track_job(&job, async {
        let mut shell = tokio::process::Command::new("/bin/sh");
        shell
            .args(["-c", "/bin/sleep 30 </dev/null >/dev/null 2>&1 & echo $!"])
            .envs(&env)
            .process_group(0)
            .stdout(std::process::Stdio::piped());
        let child = shell.spawn().unwrap();
        let group = step_group(child.id(), &env).unwrap();
        let out = child.wait_with_output().await.unwrap();
        assert!(out.status.success());
        remember_survivors(group);
        String::from_utf8(out.stdout)
            .unwrap()
            .trim()
            .parse::<i32>()
            .unwrap()
    })
    .await;
    // SAFETY: signal zero only checks that the child still exists.
    let alive = || unsafe { libc::kill(pid, 0) == 0 };
    assert!(alive());
    kill_orphans(&job, survivors).await;
    for _ in 0..40 {
        if !alive() {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    panic!("background child still alive after job teardown");
}

#[test]
fn hidden_environment_requires_recorded_identity_and_complete_argv() {
    let tag = "RUNNER_TRACKING_ID=a";
    let mut raw = 2i32.to_ne_bytes().to_vec();
    raw.extend_from_slice(b"/bin/sleep\0\0sleep\x0020");
    assert!(!darwin_matches(&raw, tag, true));
    raw.push(0);
    assert!(darwin_matches(&raw, tag, true));
    assert!(!darwin_matches(&raw, tag, false));
    raw.extend_from_slice(b"RUNNER_TRACKING_ID=b\0");
    assert!(!darwin_matches(&raw, tag, true));
    assert!(darwin_matches(&raw, "RUNNER_TRACKING_ID=b", false));
}
