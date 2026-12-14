use super::*;

fn make_workspace() -> (tempfile::TempDir, Workspace) {
    let tmp = tempfile::tempdir().unwrap();
    let work_dir = tmp.path().join("work");
    let tmp_dir = tmp.path().join("tmp");
    let tool_cache = tmp.path().join("tool-cache");

    let ws = Workspace::create(&work_dir, &tmp_dir, &tool_cache, "runner-0", "owner/repo").unwrap();
    (tmp, ws)
}

#[test]
fn creates_all_directories() {
    let (_tmp, ws) = make_workspace();

    assert!(ws.workspace_dir().exists());
    assert!(ws.runner_temp().exists());
    assert!(ws.tool_cache().exists());
    assert!(ws.env_file().exists());
    assert!(ws.path_file().exists());
    assert!(ws.output_file().exists());
    assert!(ws.event_file().exists());

    // Verify workspace path structure
    let ws_str = ws.workspace_dir().to_string_lossy();
    assert!(ws_str.ends_with("/repo/repo"));
}

#[test]
fn cleanup_removes_dirs() {
    let (_tmp, ws) = make_workspace();
    assert!(ws.workspace_dir().exists());

    ws.cleanup().unwrap();
    assert!(!ws.workspace_dir().exists());
}

#[test]
fn read_env_file_key_value() {
    let (_tmp, ws) = make_workspace();
    std::fs::write(ws.env_file(), "FOO=bar\nBAZ=qux\n").unwrap();

    let env = ws.read_env_file().unwrap();
    assert_eq!(env["FOO"], "bar");
    assert_eq!(env["BAZ"], "qux");
}

#[test]
fn read_env_file_heredoc() {
    let (_tmp, ws) = make_workspace();
    std::fs::write(ws.env_file(), "MULTI<<EOF\nline1\nline2\nEOF\nSIMPLE=val\n").unwrap();

    let env = ws.read_env_file().unwrap();
    assert_eq!(env["MULTI"], "line1\nline2");
    assert_eq!(env["SIMPLE"], "val");
}

#[test]
fn read_path_file_one_per_line() {
    let (_tmp, ws) = make_workspace();
    std::fs::write(ws.path_file(), "/usr/local/bin\n/opt/bin\n").unwrap();

    let paths = ws.read_path_file().unwrap();
    assert_eq!(paths, vec!["/usr/local/bin", "/opt/bin"]);
}

#[test]
fn write_event_file_writes_json() {
    let (_tmp, ws) = make_workspace();

    let event = serde_json::json!({
        "pull_request": {
            "number": 42,
            "head": { "ref": "feature-branch" }
        }
    });
    ws.write_event_file(&event).unwrap();

    let content = std::fs::read_to_string(ws.event_file()).unwrap();
    let parsed: serde_json::Value = serde_json::from_str(&content).unwrap();
    assert_eq!(parsed["pull_request"]["number"], 42);
}

#[test]
fn empty_files_return_empty_results() {
    let (_tmp, ws) = make_workspace();

    let env = ws.read_env_file().unwrap();
    assert!(env.is_empty());

    let paths = ws.read_path_file().unwrap();
    assert!(paths.is_empty());

    let outputs = ws.read_output_file().unwrap();
    assert!(outputs.is_empty());
}

#[test]
fn clear_sub_step_files_keeps_only_the_summary() {
    let (_tmp, ws) = make_workspace();
    std::fs::write(ws.output_file(), "name=hello\n").unwrap();
    std::fs::write(ws.env_file(), "FOO=bar\n").unwrap();
    std::fs::write(ws.path_file(), "/opt/bin\n").unwrap();
    std::fs::write(ws.state_file(), "pid=42\n").unwrap();
    std::fs::write(ws.step_summary_file(), "# Summary\n").unwrap();

    ws.clear_sub_step_files();

    assert!(ws.read_output_file().unwrap().is_empty());
    assert!(ws.read_env_file().unwrap().is_empty());
    assert!(ws.read_path_file().unwrap().is_empty());
    assert!(ws.read_state_file().unwrap().is_empty());
    assert_eq!(
        std::fs::read_to_string(ws.step_summary_file()).unwrap(),
        "# Summary\n"
    );
}

#[test]
fn dropping_one_job_keeps_the_next_workspace_and_shared_tools() {
    let (tmp, first) = make_workspace();
    let second = Workspace::create(
        &tmp.path().join("work"),
        &tmp.path().join("tmp"),
        first.tool_cache(),
        "runner-0",
        "owner/repo",
    )
    .unwrap();
    let work = first.workspace_dir().to_owned();
    let temp = first.runner_temp().to_owned();
    assert_ne!(work, second.workspace_dir());
    assert_ne!(temp, second.runner_temp());
    std::fs::write(first.tool_cache().join("tool"), "cached").unwrap();
    drop(first);
    assert!(!work.exists());
    assert!(!temp.exists());
    assert!(second.workspace_dir().is_dir());
    assert!(second.runner_temp().is_dir());
    assert!(second.tool_cache().join("tool").is_file());
}

#[test]
fn failed_initialization_reclaims_both_job_directories() {
    let dir = tempfile::tempdir().unwrap();
    let work = dir.path().join("work");
    let temp = dir.path().join("temp");
    let tools = dir.path().join("file");
    std::fs::write(&tools, "existing").unwrap();
    assert!(Workspace::create(&work, &temp, &tools, "runner", "a/b").is_err());
    for root in [work, temp] {
        assert_eq!(std::fs::read_dir(root.join("runner")).unwrap().count(), 0);
    }
    assert!(tools.is_file());
}

#[test]
fn reject_ambiguous_or_redirected_runner_directories() {
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path();
    let work = base.join("work");
    let other = base.join("other");
    std::fs::create_dir(&work).unwrap();
    std::fs::create_dir(&other).unwrap();
    std::os::unix::fs::symlink(&other, work.join("redirect")).unwrap();
    for name in ["", ".", "..", "one/two", "/absolute", "redirect"] {
        assert!(
            Workspace::create(
                &work,
                &base.join("tmp"),
                &base.join("tools"),
                name,
                "org/project"
            )
            .is_err()
        );
    }
    assert_eq!(std::fs::read_dir(other).unwrap().count(), 0);
}
