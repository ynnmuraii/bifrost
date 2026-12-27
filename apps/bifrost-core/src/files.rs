//! Bounded file workers. The session owns consent and link lifetime; no file
//! handle, local path or content ever enters input-agent IPC or tracing.
mod storage;

use protocol::{
    wire::{FileGrant, FileOffer, FileStop},
    FILE_CHUNK,
};
use ring::digest::{Context, SHA256};
use std::{
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, AtomicU8, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio::{
    fs::File,
    io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt},
};
use transport::files::{Listener, Route};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Issue {
    Name,
    Source,
    Changed,
    Limit,
    Disk,
    Exists,
    Network,
    Unknown,
    Cancelled,
    Timeout,
}
impl Issue {
    pub fn code(self) -> &'static str {
        match self {
            Self::Name => "FILE_NAME",
            Self::Source => "FILE_SOURCE",
            Self::Changed => "FILE_CHANGED",
            Self::Limit => "FILE_LIMIT",
            Self::Disk => "FILE_DISK",
            Self::Exists => "FILE_EXISTS",
            Self::Network => "FILE_NETWORK",
            Self::Unknown => "FILE_UNKNOWN",
            Self::Cancelled => "FILE_CANCELLED",
            Self::Timeout => "FILE_TIMEOUT",
        }
    }
    pub fn stop(self) -> FileStop {
        match self {
            Self::Exists => FileStop::Exists,
            Self::Limit => FileStop::Limit,
            Self::Changed => FileStop::Changed,
            Self::Cancelled => FileStop::Cancelled,
            _ => FileStop::Failed,
        }
    }
}

const RUNNING: u8 = 0;
const CANCELLED: u8 = 1;
const WAIT_SAVED: u8 = 2;
const PUBLISHING: u8 = 3;
const FINISHED: u8 = 4;

#[derive(Default)]
pub(crate) struct Progress {
    pub bytes: AtomicU64,
    pub size: AtomicU64,
    gate: AtomicU8,
}
impl Progress {
    pub fn waiting(&self) -> bool {
        self.gate.load(Ordering::Acquire) == WAIT_SAVED
    }
    /// A successful CAS orders cancellation *before* publication. Losing to
    /// publication means the outcome must come from the writer, never an abort.
    /// Return whether the recipient may already be publishing, from the very
    /// same atomic transition that stopped the sender.
    pub fn cancel(&self) -> Option<bool> {
        self.gate
            .try_update(Ordering::AcqRel, Ordering::Acquire, |v| {
                matches!(v, RUNNING | WAIT_SAVED).then_some(CANCELLED)
            })
            .ok()
            .map(|prior| prior == WAIT_SAVED)
    }
    fn local_failure(&self, issue: Issue) -> Issue {
        // Dropping the data socket can make the peer send a generic failure
        // before the next control turn. Preserve the more specific local cause.
        let _ = self.advance(FINISHED);
        issue
    }
    fn advance(&self, next: u8) -> Result<(), Issue> {
        self.gate
            .compare_exchange(RUNNING, next, Ordering::AcqRel, Ordering::Acquire)
            .map(|_| ())
            .map_err(|_| Issue::Cancelled)
    }
}

pub(crate) struct Source {
    file: File,
    pub offer: FileOffer,
}

pub(crate) struct Destination {
    part: storage::Part,
    file: File,
    offer: FileOffer,
    pub listener: Listener,
}

pub(crate) enum Completion {
    Prepared(Source),
    Reserved(Box<Destination>),
    Sent,
    Saved,
}

pub(crate) type Work = Result<Completion, Issue>;

pub(crate) fn source_name(path: &Path) -> Result<&str, Issue> {
    storage::source_name(path)
}

async fn read(file: &mut File, buf: &mut Vec<u8>, remaining: u64) -> Result<(), Issue> {
    buf.resize(remaining.min(FILE_CHUNK as u64) as usize, 0);
    file.read_exact(buf).await.map_err(|_| Issue::Changed)?;
    Ok(())
}

async fn eof(file: &mut File) -> Result<(), Issue> {
    if file.read(&mut [0]).await.map_err(|_| Issue::Source)? == 0 {
        Ok(())
    } else {
        Err(Issue::Changed)
    }
}

pub(crate) async fn prepare(path: PathBuf, progress: Arc<Progress>) -> Work {
    let name = source_name(&path)?.to_owned();
    let (file, size) = tokio::task::spawn_blocking(move || storage::source(&path))
        .await
        .map_err(|_| Issue::Source)??;
    progress.size.store(size, Ordering::Relaxed);
    let mut file = File::from_std(file);
    let mut hash = Context::new(&SHA256);
    let mut bytes = Vec::with_capacity(FILE_CHUNK);
    let mut left = size;
    while left > 0 {
        read(&mut file, &mut bytes, left).await?;
        hash.update(&bytes);
        left -= bytes.len() as u64;
        progress.bytes.store(size - left, Ordering::Relaxed);
    }
    eof(&mut file).await?;
    file.rewind().await.map_err(|_| Issue::Source)?;
    Ok(Completion::Prepared(Source {
        file,
        offer: FileOffer {
            name,
            size,
            sha256: hash.finish().as_ref().to_vec(),
        },
    }))
}

pub(crate) async fn send(
    mut source: Source,
    route: Route,
    grant: FileGrant,
    progress: Arc<Progress>,
) -> Work {
    const RATE: u64 = 16 * 1024 * 1024;
    let mut channel = route.connect(grant).await.map_err(|_| Issue::Network)?;
    let mut hash = Context::new(&SHA256);
    let mut bytes = Vec::with_capacity(FILE_CHUNK);
    let size = source.offer.size;
    let mut left = size;
    let mut next = tokio::time::Instant::now();
    while left > 0 {
        read(&mut source.file, &mut bytes, left)
            .await
            .map_err(|e| progress.local_failure(e))?;
        hash.update(&bytes);
        let n = bytes.len() as u64;
        if next > tokio::time::Instant::now() {
            tokio::time::sleep_until(next).await;
        }
        next = tokio::time::Instant::now() + Duration::from_micros(n * 1_000_000 / RATE);
        (channel, bytes) = channel.chunk(bytes).await.map_err(|_| Issue::Network)?;
        left -= n;
        progress.bytes.store(size - left, Ordering::Relaxed);
    }
    eof(&mut source.file)
        .await
        .map_err(|e| progress.local_failure(e))?;
    if hash.finish().as_ref() != source.offer.sha256 {
        return Err(progress.local_failure(Issue::Changed));
    }
    progress.advance(WAIT_SAVED)?;
    let receipt = channel.finish().await.map_err(|_| Issue::Unknown)?;
    receipt.saved().await.map_err(|_| Issue::Unknown)?;
    progress.gate.store(FINISHED, Ordering::Release);
    Ok(Completion::Sent)
}

pub(crate) async fn reserve(dir: PathBuf, offer: FileOffer, route: Route) -> Work {
    let (part, file, offer) = tokio::task::spawn_blocking(move || {
        let (part, file) = storage::Part::reserve(&dir, &offer)?;
        Ok::<_, Issue>((part, file, offer))
    })
    .await
    .map_err(|_| Issue::Disk)??;
    let listener = route.listen().await.map_err(|_| Issue::Network)?;
    Ok(Completion::Reserved(Box::new(Destination {
        part,
        file: File::from_std(file),
        offer,
        listener,
    })))
}

pub(crate) async fn receive(target: Destination, progress: Arc<Progress>) -> Work {
    let Destination {
        part,
        mut file,
        offer,
        listener,
    } = target;
    let mut channel = listener.accept().await.map_err(|_| Issue::Network)?;
    let mut hash = Context::new(&SHA256);
    let mut size = 0;
    while let Some(bytes) = channel.chunk().await.map_err(|_| Issue::Network)? {
        hash.update(&bytes);
        file.write_all(&bytes)
            .await
            .map_err(|_| progress.local_failure(Issue::Disk))?;
        size += bytes.len() as u64;
        progress.bytes.store(size, Ordering::Relaxed);
    }
    if size != offer.size || hash.finish().as_ref() != offer.sha256 {
        return Err(progress.local_failure(Issue::Changed));
    }
    file.flush()
        .await
        .map_err(|_| progress.local_failure(Issue::Disk))?;
    file.sync_all()
        .await
        .map_err(|_| progress.local_failure(Issue::Disk))?;
    drop(file);
    let saved = tokio::task::spawn_blocking(move || {
        part.protect().map_err(|e| progress.local_failure(e))?;
        if !channel.still_authorized() {
            return Err(Issue::Network);
        }
        progress.advance(PUBLISHING)?;
        part.publish()?;
        progress.gate.store(FINISHED, Ordering::Release);
        Ok(channel)
    })
    .await
    .map_err(|_| Issue::Disk)??;
    // Publication is irreversible. A missed receipt makes the result uncertain
    // for the sender, not a local failure or a reason to unlink the user's file.
    let _ = saved.saved().await;
    Ok(Completion::Saved)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn files_publication_and_cancel_have_one_winner() {
        let cancelled = Progress::default();
        assert_eq!(cancelled.cancel(), Some(false));
        assert_eq!(cancelled.advance(PUBLISHING), Err(Issue::Cancelled));
        let saving = Progress::default();
        saving.advance(PUBLISHING).unwrap();
        assert_eq!(saving.cancel(), None);
        let sending = Progress::default();
        sending.advance(WAIT_SAVED).unwrap();
        assert_eq!(sending.cancel(), Some(true));
        let changed = Progress::default();
        assert_eq!(changed.local_failure(Issue::Changed), Issue::Changed);
        assert_eq!(changed.cancel(), None);
    }
}
