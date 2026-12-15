use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, Result};
use tokio::io::AsyncWriteExt;
use tokio::sync::RwLock;

use super::error::CacheError;
use super::scope::CacheScope;

use axum::body::{Body, Bytes};
use futures::StreamExt;
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncSeekExt, BufWriter};
use tokio::sync::{Mutex, Semaphore};

const MAX_SESSIONS: usize = 1024;
const MAX_CHUNKS: usize = 16384;
const ACTIVE_STREAMS: usize = 4;
const BUFFER_SIZE: usize = 256 * 1024;
const READ_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Default)]
struct Progress {
    // Disjoint half-open ranges. Out-of-order chunks and exact retries are legal.
    ranges: BTreeMap<u64, u64>,
    covered: u64,
    extent: u64,
    closed: bool,
    // Retain Tokio's handle during cancellation. The next seek waits for
    // any in-flight blocking write before a retry can overwrite that range.
    writer: Option<tokio::fs::File>,
}

struct PendingFile {
    path: PathBuf,
    used: Arc<AtomicU64>,
    reserved: AtomicU64,
    keep: std::sync::atomic::AtomicBool,
}

impl Drop for PendingFile {
    fn drop(&mut self) {
        if !self.keep.load(Ordering::Relaxed) {
            let _ = std::fs::remove_file(&self.path);
        }
        self.used
            .fetch_sub(*self.reserved.get_mut(), Ordering::Relaxed);
    }
}

struct UploadSession {
    key: String,
    version: String,
    scope_repo: String,
    scope_ref: String,
    /// Token of the job that reserved the session. Once it is revoked, nobody can commit.
    token: String,
    file: PendingFile,
    progress: Mutex<Progress>,
    cancelled: tokio_util::sync::CancellationToken,
}

impl UploadSession {
    /// Upload ids are sequential, so a session must only be usable from the scope that reserved it.
    fn is_owned_by(&self, scope: &CacheScope) -> bool {
        self.scope_repo == scope.repo && self.scope_ref == scope.git_ref
    }
}

/// Manages chunked upload sessions for the cache API.
///
/// Flow: reserve() -> write_chunk() -> commit()
pub struct UploadTracker {
    next_id: AtomicU64,
    sessions: RwLock<HashMap<u64, Arc<UploadSession>>>,
    streams: Semaphore,
    used: Arc<AtomicU64>,
    limit: u64,
    tmp_dir: PathBuf,
}

impl UploadTracker {
    pub fn new(tmp_dir: PathBuf) -> Self {
        Self::with_limit(tmp_dir, u64::MAX)
    }

    pub(super) fn with_limit(tmp_dir: PathBuf, limit: u64) -> Self {
        Self {
            streams: Semaphore::new(ACTIVE_STREAMS),
            used: Arc::new(AtomicU64::new(0)),
            limit,
            next_id: AtomicU64::new(1),
            sessions: RwLock::new(HashMap::new()),
            tmp_dir,
        }
    }

    /// Reserve a new upload session. Returns the cache ID.
    pub async fn reserve(
        &self,
        key: String,
        version: String,
        scope_repo: String,
        scope_ref: String,
        token: String,
    ) -> Result<u64> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let tmp_path = self.tmp_dir.join(format!("upload-{id}.tmp"));

        // Create empty file
        tokio::fs::File::create_new(&tmp_path)
            .await
            .with_context(|| format!("creating upload file {}", tmp_path.display()))?;

        let session = UploadSession {
            key,
            version,
            scope_repo,
            scope_ref,
            token,
            file: PendingFile {
                path: tmp_path,
                used: self.used.clone(),
                reserved: AtomicU64::new(0),
                keep: false.into(),
            },
            progress: Mutex::default(),
            cancelled: Default::default(),
        };

        let mut sessions = self.sessions.write().await;
        anyhow::ensure!(sessions.len() < MAX_SESSIONS, "too many pending uploads");
        sessions.insert(id, Arc::new(session));
        Ok(id)
    }

    pub(super) async fn owns(&self, id: u64, token: &str) -> bool {
        self.sessions
            .read()
            .await
            .get(&id)
            .is_some_and(|s| s.token == token)
    }

    async fn session(&self, id: u64, scope: &CacheScope) -> Result<Arc<UploadSession>> {
        Ok(self
            .sessions
            .read()
            .await
            .get(&id)
            .filter(|s| s.is_owned_by(scope))
            .cloned()
            .ok_or(CacheError::UploadNotFound(id))?)
    }

    pub async fn write_chunk(
        &self,
        id: u64,
        scope: &CacheScope,
        offset: u64,
        data: &[u8],
    ) -> Result<()> {
        self.write_body(
            id,
            scope,
            offset,
            data.len() as u64,
            Body::from(Bytes::copy_from_slice(data)),
        )
        .await
    }

    pub(super) async fn write_body(
        &self,
        id: u64,
        scope: &CacheScope,
        offset: u64,
        len: u64,
        body: Body,
    ) -> Result<()> {
        let end = offset.checked_add(len).context("cache range overflow")?;
        let session = self.session(id, scope).await?;
        let mut state = session.progress.lock().await;
        anyhow::ensure!(!state.closed && len > 0, "invalid upload");
        let retry = state.ranges.get(&offset) == Some(&end);
        if !retry {
            anyhow::ensure!(state.ranges.len() < MAX_CHUNKS, "too many cache chunks");
            if let Some((_, prev_end)) = state.ranges.range(..end).next_back() {
                anyhow::ensure!(*prev_end <= offset, "overlapping cache chunks");
            }
        }
        let _permit = tokio::select! {
            _ = session.cancelled.cancelled() => anyhow::bail!("upload abandoned"),
            permit = self.streams.acquire() => permit?,
        };
        let growth = end.saturating_sub(state.extent);
        self.used
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
                used.checked_add(growth).filter(|v| *v <= self.limit)
            })
            .map_err(|_| CacheError::UploadLimit)?;
        state.extent += growth;
        session.file.reserved.store(state.extent, Ordering::Relaxed);

        // Invalidate a retry before the first write. A failed or cancelled PATCH
        // must never leave a previously complete range eligible for commit.
        if retry {
            state.ranges.remove(&offset);
            state.covered -= len;
        }
        if state.writer.is_none() {
            state.writer = Some(
                tokio::fs::OpenOptions::new()
                    .write(true)
                    .open(&session.file.path)
                    .await?,
            );
        }
        let file = state.writer.as_mut().context("missing upload file")?;
        file.seek(std::io::SeekFrom::Start(offset)).await?;
        let mut writer = BufWriter::with_capacity(BUFFER_SIZE, file);
        let mut stream = body.into_data_stream();
        let mut remaining = len;
        loop {
            let next = tokio::select! {
                _ = session.cancelled.cancelled() => anyhow::bail!("upload abandoned"),
                next = tokio::time::timeout(READ_TIMEOUT,stream.next()) => next?,
            };
            let Some(frame) = next else { break };
            let frame = frame?;
            remaining = remaining
                .checked_sub(frame.len() as u64)
                .context("cache chunk exceeds range")?;
            for block in frame.chunks(BUFFER_SIZE) {
                writer.write_all(block).await?;
            }
        }
        anyhow::ensure!(remaining == 0, "truncated cache chunk");
        writer.flush().await?;
        // Do not keep file descriptors open between successful PATCHes.
        state.writer = None;
        state.ranges.insert(offset, end);
        state.covered += len;
        Ok(())
    }

    async fn finish(
        &self,
        id: u64,
        scope: &CacheScope,
        expected_size: u64,
    ) -> Result<Arc<UploadSession>> {
        let session = self.session(id, scope).await?;
        let mut state = session.progress.lock().await;
        self.sessions
            .write()
            .await
            .remove(&id)
            .ok_or(CacheError::UploadNotFound(id))?;
        state.closed = true;
        if state.extent != expected_size || state.covered != expected_size {
            return Err(CacheError::SizeMismatch {
                committed: state.covered,
                expected: expected_size,
            }
            .into());
        }
        drop(state);
        Ok(session)
    }

    /// Transfer the completed file to the caller.
    pub async fn commit(
        &self,
        id: u64,
        scope: &CacheScope,
        expected_size: u64,
    ) -> Result<(String, String, String, String, PathBuf, u64)> {
        let s = self.finish(id, scope, expected_size).await?;
        s.file.keep.store(true, Ordering::Relaxed);
        Ok((
            s.key.clone(),
            s.version.clone(),
            s.scope_repo.clone(),
            s.scope_ref.clone(),
            s.file.path.clone(),
            expected_size,
        ))
    }

    /// Keep the temporary storage reservation through hashing and publication.
    pub(super) async fn publish(
        &self,
        id: u64,
        scope: &CacheScope,
        size: u64,
        store: &super::store::BlobStore,
    ) -> Result<(String, String, String)> {
        let s = self.finish(id, scope, size).await?;
        let hash = store.store_from_file(&s.file.path).await?;
        Ok((s.key.clone(), s.version.clone(), hash))
    }

    pub async fn discard_abandoned(&self, is_live: impl Fn(&str) -> bool) -> usize {
        let mut sessions = self.sessions.write().await;
        let ids: Vec<_> = sessions
            .iter()
            .filter(|(_, s)| !is_live(&s.token))
            .map(|(id, _)| *id)
            .collect();
        let removed: Vec<_> = ids.iter().filter_map(|id| sessions.remove(id)).collect();
        drop(sessions);
        for session in &removed {
            session.cancelled.cancel();
        }
        removed.len()
    }

    /// Clean up stale tmp files in the tmp directory (from previous crashes).
    pub fn cleanup_stale_files(tmp_dir: &Path) {
        if let Ok(entries) = std::fs::read_dir(tmp_dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("upload-") && n.ends_with(".tmp"))
                {
                    let _ = std::fs::remove_file(&path);
                }
            }
        }
    }
}

/// Parse a Content-Range header value like "bytes 0-99/*" or "bytes 0-99/200".
/// Returns (start, end) where both are inclusive.
pub fn parse_content_range(header: &str) -> Result<(u64, u64), CacheError> {
    let header = header.trim();
    let rest = header
        .strip_prefix("bytes ")
        .ok_or_else(|| CacheError::InvalidContentRange(header.to_string()))?;

    let invalid = || CacheError::InvalidContentRange(header.to_owned());
    let (range, total) = rest.split_once('/').ok_or_else(invalid)?;
    let (start, end) = range.split_once('-').ok_or_else(invalid)?;
    let number = |s: &str| {
        s.bytes()
            .all(|b| b.is_ascii_digit())
            .then(|| s.parse::<u64>().ok())
            .flatten()
            .ok_or_else(invalid)
    };
    let (start, end) = (number(start)?, number(end)?);
    if start > end || end == u64::MAX || (total != "*" && number(total)? <= end) {
        return Err(invalid());
    }
    Ok((start, end))
}

#[cfg(test)]
#[path = "upload_test.rs"]
mod upload_test;
