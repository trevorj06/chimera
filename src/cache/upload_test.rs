use tempfile::TempDir;

use super::*;

fn main_scope() -> CacheScope {
    CacheScope {
        repo: "owner/repo".into(),
        git_ref: "refs/heads/main".into(),
        fallback_refs: vec!["refs/heads/main".into()],
    }
}

fn make_tracker(tmp: &TempDir) -> UploadTracker {
    let tmp_dir = tmp.path().join("uploads");
    std::fs::create_dir_all(&tmp_dir).unwrap();
    UploadTracker::new(tmp_dir)
}

#[tokio::test]
async fn reserve_and_commit() {
    let tmp = TempDir::new().unwrap();
    let tracker = make_tracker(&tmp);

    let id = tracker
        .reserve(
            "my-key".into(),
            "my-version".into(),
            "owner/repo".into(),
            "refs/heads/main".into(),
            "job-token".into(),
        )
        .await
        .unwrap();

    let data = b"hello world";
    tracker
        .write_chunk(id, &main_scope(), 0, data)
        .await
        .unwrap();

    let (key, version, scope_repo, scope_ref, path, size) = tracker
        .commit(id, &main_scope(), data.len() as u64)
        .await
        .unwrap();
    assert_eq!(key, "my-key");
    assert_eq!(version, "my-version");
    assert_eq!(scope_repo, "owner/repo");
    assert_eq!(scope_ref, "refs/heads/main");
    assert_eq!(size, data.len() as u64);

    let content = std::fs::read(path).unwrap();
    assert_eq!(content, data);
}

#[tokio::test]
async fn chunked_upload() {
    let tmp = TempDir::new().unwrap();
    let tracker = make_tracker(&tmp);

    let id = tracker
        .reserve(
            "k".into(),
            "v".into(),
            "owner/repo".into(),
            "refs/heads/main".into(),
            "job-token".into(),
        )
        .await
        .unwrap();

    tracker
        .write_chunk(id, &main_scope(), 0, b"hello")
        .await
        .unwrap();
    tracker
        .write_chunk(id, &main_scope(), 5, b" world")
        .await
        .unwrap();

    let (_, _, _, _, path, size) = tracker.commit(id, &main_scope(), 11).await.unwrap();
    assert_eq!(size, 11);

    let content = std::fs::read(path).unwrap();
    assert_eq!(content, b"hello world");
}

#[tokio::test]
async fn size_mismatch() {
    let tmp = TempDir::new().unwrap();
    let tracker = make_tracker(&tmp);

    let id = tracker
        .reserve(
            "k".into(),
            "v".into(),
            "owner/repo".into(),
            "refs/heads/main".into(),
            "job-token".into(),
        )
        .await
        .unwrap();
    tracker
        .write_chunk(id, &main_scope(), 0, b"short")
        .await
        .unwrap();

    let result = tracker.commit(id, &main_scope(), 100).await;
    assert!(result.is_err());
    let err = result.unwrap_err();
    assert!(err.to_string().contains("does not match"));
}

#[tokio::test]
async fn upload_not_found() {
    let tmp = TempDir::new().unwrap();
    let tracker = make_tracker(&tmp);

    let result = tracker.write_chunk(999, &main_scope(), 0, b"data").await;
    assert!(result.is_err());
}

#[tokio::test]
async fn other_scope_cannot_write_or_commit_upload() {
    let tmp = TempDir::new().unwrap();
    let tracker = make_tracker(&tmp);
    let id = tracker
        .reserve(
            "k".into(),
            "v".into(),
            "owner/repo".into(),
            "refs/heads/main".into(),
            "job-token".into(),
        )
        .await
        .unwrap();
    let other_branch = CacheScope {
        git_ref: "refs/pull/7/merge".into(),
        ..main_scope()
    };
    let other_repo = CacheScope {
        repo: "attacker/repo".into(),
        ..main_scope()
    };

    let foreign_write = tracker.write_chunk(id, &other_branch, 0, b"evil").await;
    let foreign_commit = tracker.commit(id, &other_repo, 0).await;

    assert!(foreign_write.is_err());
    assert!(foreign_commit.is_err());
    tracker
        .write_chunk(id, &main_scope(), 0, b"ok")
        .await
        .unwrap();
    let (_, _, _, _, path, _) = tracker.commit(id, &main_scope(), 2).await.unwrap();
    assert_eq!(std::fs::read(path).unwrap(), b"ok");
}

#[test]
fn parse_content_range_valid() {
    let (start, end) = parse_content_range("bytes 0-99/*").unwrap();
    assert_eq!(start, 0);
    assert_eq!(end, 99);
}

#[test]
fn parse_content_range_with_total() {
    let (start, end) = parse_content_range("bytes 100-199/200").unwrap();
    assert_eq!(start, 100);
    assert_eq!(end, 199);
}

#[test]
fn parse_content_range_invalid() {
    assert!(parse_content_range("invalid").is_err());
    assert!(parse_content_range("bytes abc-def/*").is_err());
    assert!(parse_content_range("bytes 0/*").is_err());
}

#[tokio::test]
async fn cleanup_stale_files() {
    let tmp = TempDir::new().unwrap();
    let upload_dir = tmp.path().join("uploads");
    std::fs::create_dir_all(&upload_dir).unwrap();

    // Create stale upload files
    std::fs::write(upload_dir.join("upload-1.tmp"), "stale").unwrap();
    std::fs::write(upload_dir.join("upload-2.tmp"), "stale").unwrap();
    // Non-upload file should be left alone
    std::fs::write(upload_dir.join("other.txt"), "keep").unwrap();

    UploadTracker::cleanup_stale_files(&upload_dir);

    assert!(!upload_dir.join("upload-1.tmp").exists());
    assert!(!upload_dir.join("upload-2.tmp").exists());
    assert!(upload_dir.join("other.txt").exists());
}

async fn reserve_for(tracker: &UploadTracker, token: &str) -> u64 {
    tracker
        .reserve(
            "k".into(),
            "v".into(),
            "owner/repo".into(),
            "refs/heads/main".into(),
            token.into(),
        )
        .await
        .unwrap()
}

#[tokio::test]
async fn discard_abandoned_drops_only_sessions_of_dead_tokens() {
    let tmp = TempDir::new().unwrap();
    let tracker = make_tracker(&tmp);
    let dead = reserve_for(&tracker, "ended-job").await;
    let live = reserve_for(&tracker, "running-job").await;
    tracker
        .write_chunk(dead, &main_scope(), 0, b"partial")
        .await
        .unwrap();
    tracker
        .write_chunk(live, &main_scope(), 0, b"data")
        .await
        .unwrap();

    let discarded = tracker
        .discard_abandoned(|token| token == "running-job")
        .await;

    assert_eq!(discarded, 1);
    assert!(tracker.commit(dead, &main_scope(), 7).await.is_err());
    assert!(tracker.commit(live, &main_scope(), 4).await.is_ok());
}

#[tokio::test]
async fn discard_abandoned_removes_partial_upload_file() {
    let tmp = TempDir::new().unwrap();
    let tracker = make_tracker(&tmp);
    reserve_for(&tracker, "ended-job").await;
    let uploads_dir = tmp.path().join("uploads");
    assert_eq!(std::fs::read_dir(&uploads_dir).unwrap().count(), 1);

    tracker.discard_abandoned(|_| false).await;

    assert_eq!(std::fs::read_dir(&uploads_dir).unwrap().count(), 0);
}

#[test]
fn reject_malformed_or_overflowing_ranges() {
    for range in [
        "bytes 9-7/*",
        "bytes 0-2/2",
        "bytes 1-3",
        "bytes 0-1/*/2",
        "bytes 0-18446744073709551615/*",
    ] {
        assert!(parse_content_range(range).is_err(), "{range}");
    }
}

#[tokio::test]
async fn independent_streams_and_ordered_commit() {
    let tmp = TempDir::new().unwrap();
    let tracker = make_tracker(&tmp);
    let scope = main_scope();
    let slow = reserve_for(&tracker, "slow").await;
    let fast = reserve_for(&tracker, "fast").await;
    let (tx, rx) = tokio::sync::oneshot::channel::<Bytes>();
    let stream = futures::stream::once(rx);
    let write = tracker.write_body(slow, &scope, 0, 3, Body::from_stream(stream));
    tokio::pin!(write);
    assert!(futures::poll!(&mut write).is_pending());
    let commit = tracker.commit(slow, &scope, 3);
    tokio::pin!(commit);
    assert!(futures::poll!(&mut commit).is_pending());
    tokio::time::timeout(Duration::from_secs(2), async {
        tracker.write_chunk(fast, &scope, 2, b"cd").await.unwrap();
        tracker.write_chunk(fast, &scope, 0, b"ab").await.unwrap();
        let result = tracker.commit(fast, &scope, 4).await.unwrap();
        assert_eq!(std::fs::read(result.4).unwrap(), b"abcd");
    })
    .await
    .unwrap();
    tx.send(Bytes::from_static(b"end")).unwrap();
    write.await.unwrap();
    let result = commit.await.unwrap();
    assert_eq!(std::fs::read(result.4).unwrap(), b"end");
}

#[tokio::test]
async fn failed_retry_and_sparse_files_cannot_commit() {
    let tmp = TempDir::new().unwrap();
    let tracker = make_tracker(&tmp);
    let scope = main_scope();
    let id = reserve_for(&tracker, "one").await;
    tracker.write_chunk(id, &scope, 2, b"cd").await.unwrap();
    assert!(tracker.commit(id, &scope, 4).await.is_err());
    let id = reserve_for(&tracker, "two").await;
    tracker.write_chunk(id, &scope, 0, b"abcd").await.unwrap();
    assert!(tracker.write_chunk(id, &scope, 1, b"xy").await.is_err());
    assert!(
        tracker
            .write_body(id, &scope, 0, 4, Body::from("xyz"))
            .await
            .is_err()
    );
    assert!(tracker.commit(id, &scope, 4).await.is_err());
}

#[tokio::test]
async fn cancellation_releases_writer_and_abandonment_returns_quota() {
    let tmp = TempDir::new().unwrap();
    let tracker = UploadTracker::with_limit(tmp.path().to_owned(), 4);
    let scope = main_scope();
    let id = reserve_for(&tracker, "old").await;
    let next = reserve_for(&tracker, "new").await;
    tracker.write_chunk(id, &scope, 0, b"abcd").await.unwrap();
    {
        let body = Body::from_stream(futures::stream::pending::<std::io::Result<Bytes>>());
        let retry = tracker.write_body(id, &scope, 0, 4, body);
        tokio::pin!(retry);
        assert!(futures::poll!(&mut retry).is_pending());
    }
    assert!(tracker.write_chunk(next, &scope, 0, b"x").await.is_err());
    assert_eq!(tracker.discard_abandoned(|t| t == "new").await, 1);
    tracker.write_chunk(next, &scope, 0, b"good").await.unwrap();
    tracker.commit(next, &scope, 4).await.unwrap();
}

#[tokio::test]
async fn abandoned_stream_releases_its_slot_without_another_frame() {
    let tmp = TempDir::new().unwrap();
    let tracker = make_tracker(&tmp);
    let scope = main_scope();
    let id = reserve_for(&tracker, "old").await;
    let body = Body::from_stream(futures::stream::pending::<std::io::Result<Bytes>>());
    let write = tracker.write_body(id, &scope, 0, 5, body);
    tokio::pin!(write);
    assert!(futures::poll!(&mut write).is_pending());
    assert_eq!(tracker.discard_abandoned(|_| false).await, 1);
    assert!(
        tokio::time::timeout(Duration::from_secs(2), write)
            .await
            .unwrap()
            .is_err()
    );
    assert_eq!(tracker.streams.available_permits(), ACTIVE_STREAMS);
}

#[tokio::test]
async fn cancelled_retry_requires_a_complete_rewrite() {
    let tmp = TempDir::new().unwrap();
    let tracker = make_tracker(&tmp);
    let scope = main_scope();
    let id = reserve_for(&tracker, "active").await;
    let len = BUFFER_SIZE * 2;
    tracker
        .write_chunk(id, &scope, 0, &vec![1; len])
        .await
        .unwrap();
    {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let stream = futures::stream::once(async {
            Ok::<_, std::io::Error>(Bytes::from(vec![2; BUFFER_SIZE]))
        })
        .chain(futures::stream::once(async move {
            tx.send(()).unwrap();
            std::future::pending().await
        }));
        let write = tracker.write_body(id, &scope, 0, len as u64, Body::from_stream(stream));
        tokio::select! {
            _ = write => panic!("unexpected completion"),
            _ = rx => {}
        }
    }
    let replacement = vec![3; len];
    tracker
        .write_chunk(id, &scope, 0, &replacement)
        .await
        .unwrap();
    let result = tracker.commit(id, &scope, len as u64).await.unwrap();
    assert_eq!(std::fs::read(result.4).unwrap(), replacement);
}
