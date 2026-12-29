use std::{
    path::PathBuf,
    sync::atomic::{AtomicUsize, Ordering},
};

#[cfg(test)]
use std::{io, path::Path, sync::Mutex};
#[cfg(test)]
use tempfile::{NamedTempFile, TempDir, TempPath};
#[cfg(test)]
use tokio::{
    fs::File,
    io::{AsyncWriteExt, BufWriter},
};
#[cfg(test)]
use uuid::Uuid;

use super::{
    Runtime,
    bash_log_guest::GuestSpool,
    bash_tail::{MAX_BYTES, Tail},
};

const LOG_QUOTA: usize = 64 * 1024 * 1024;

pub(super) struct LogStore {
    used: AtomicUsize,
    quota: usize,
    #[cfg(test)]
    host: Option<HostLogs>,
}

impl LogStore {
    pub(super) fn guest() -> Self {
        Self {
            used: AtomicUsize::new(0),
            quota: LOG_QUOTA,
            #[cfg(test)]
            host: None,
        }
    }

    #[cfg(test)]
    pub(super) fn host() -> Result<Self, String> {
        Self::new(Path::new("/tmp"), LOG_QUOTA).map_err(reason)
    }

    #[cfg(test)]
    fn new(parent: &Path, quota: usize) -> io::Result<Self> {
        let directory = tempfile::Builder::new()
            .prefix("lm-bash-")
            .tempdir_in(parent)?;
        let staging = directory.path().join("staging");
        let published = directory.path().join("logs");
        std::fs::create_dir(&staging)?;
        std::fs::create_dir(&published)?;
        Ok(Self {
            used: AtomicUsize::new(0),
            quota,
            host: Some(HostLogs {
                directory: Mutex::new(Some(directory)),
                staging,
                published,
            }),
        })
    }

    #[cfg(test)]
    pub(super) fn close(&self) -> io::Result<()> {
        if let Some(host) = &self.host
            && let Some(directory) = host.directory.lock().unwrap().take()
        {
            directory.close()?;
        }
        Ok(())
    }

    fn open<'a>(&'a self, runtime: &'a Runtime) -> Result<Spool<'a>, String> {
        let file = match runtime {
            Runtime::Microsandbox(sandbox) => SpoolFile::Guest(GuestSpool::new(sandbox)),
            #[cfg(test)]
            Runtime::Host => {
                let host = self.host.as_ref().expect("host test log store");
                let (file, path) = NamedTempFile::new_in(&host.staging)
                    .map_err(reason)?
                    .into_parts();
                SpoolFile::Host(HostSpool {
                    file: BufWriter::with_capacity(64 * 1024, File::from_std(file)),
                    path,
                    published: &host.published,
                })
            }
        };
        Ok(Spool {
            store: self,
            file,
            reserved: 0,
        })
    }
}

#[cfg(test)]
struct HostLogs {
    directory: Mutex<Option<TempDir>>,
    staging: PathBuf,
    published: PathBuf,
}

#[cfg(test)]
struct HostSpool<'a> {
    file: BufWriter<File>,
    path: TempPath,
    published: &'a Path,
}

enum SpoolFile<'a> {
    Guest(GuestSpool<'a>),
    #[cfg(test)]
    Host(HostSpool<'a>),
}

struct Spool<'a> {
    store: &'a LogStore,
    file: SpoolFile<'a>,
    reserved: usize,
}

impl Spool<'_> {
    async fn write(&mut self, bytes: &[u8]) -> Result<(), String> {
        if bytes.is_empty() {
            return Ok(());
        }
        self.store
            .used
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
                used.checked_add(bytes.len())
                    .filter(|total| *total <= self.store.quota)
            })
            .map_err(|_| "per-prompt log quota exceeded".to_owned())?;
        self.reserved += bytes.len();
        match &mut self.file {
            SpoolFile::Guest(spool) => spool.write(bytes).await,
            #[cfg(test)]
            SpoolFile::Host(spool) => spool.file.write_all(bytes).await.map_err(reason),
        }
    }

    async fn publish(mut self) -> Result<PathBuf, String> {
        let result = match &mut self.file {
            SpoolFile::Guest(spool) => spool.publish().await,
            #[cfg(test)]
            SpoolFile::Host(spool) => {
                async {
                    spool.file.flush().await.map_err(reason)?;
                    let path = spool
                        .published
                        .join(format!("{}.log", Uuid::new_v4().simple()));
                    std::fs::rename(&spool.path, &path).map_err(reason)?;
                    Ok(path)
                }
                .await
            }
        };
        if result.is_ok() {
            self.reserved = 0;
        } else {
            self.discard().await;
        }
        result
    }

    async fn discard(&mut self) {
        // If a guest file might still exist, keep its reservation until VM
        // shutdown rather than letting repeated failures exceed the quota.
        match &mut self.file {
            SpoolFile::Guest(spool) if self.reserved != 0 => {
                if !spool.discard().await {
                    self.reserved = 0;
                }
            }
            _ => {}
        }
    }
}

impl Drop for Spool<'_> {
    fn drop(&mut self) {
        self.store.used.fetch_sub(self.reserved, Ordering::Relaxed);
    }
}

// Only pass the OS reason to the model, not an operation's host path.
#[cfg(test)]
fn reason(error: io::Error) -> String {
    if error.kind() == io::ErrorKind::StorageFull {
        return "no space left on device".into();
    }
    match error.raw_os_error() {
        Some(code) => io::Error::from_raw_os_error(code).to_string(),
        None => error.kind().to_string(),
    }
}

enum Log<'a> {
    Prefix(Vec<u8>),
    Spooling(Box<Spool<'a>>),
    Failed(String),
}

pub(super) struct BashCapture<'a> {
    tail: Tail,
    store: Result<&'a LogStore, &'a str>,
    runtime: &'a Runtime,
    log: Log<'a>,
}

impl<'a> BashCapture<'a> {
    pub(super) fn new(store: Result<&'a LogStore, &'a str>, runtime: &'a Runtime) -> Self {
        Self {
            tail: Tail::default(),
            store,
            runtime,
            log: Log::Prefix(Vec::new()),
        }
    }

    pub(super) async fn push(&mut self, bytes: &[u8]) {
        self.tail.push(bytes);
        if self.tail.truncated() {
            self.start_log().await;
        }
        match &mut self.log {
            Log::Prefix(prefix) => {
                // Lossy UTF-8 never shrinks the raw bytes, except for a pending
                // incomplete sequence (at most three bytes).
                debug_assert!(prefix.len() + bytes.len() <= MAX_BYTES + 3);
                prefix.extend_from_slice(bytes);
            }
            Log::Spooling(spool) => {
                if let Err(error) = spool.write(bytes).await {
                    spool.discard().await;
                    self.log = Log::Failed(error);
                }
            }
            Log::Failed(_) => {}
        }
    }

    pub(super) async fn discard(&mut self) {
        if let Log::Spooling(spool) = &mut self.log {
            spool.discard().await;
        }
    }

    async fn start_log(&mut self) {
        if let Log::Prefix(prefix) = &mut self.log {
            let prefix = std::mem::take(prefix);
            self.log = match self
                .store
                .map_err(str::to_owned)
                .and_then(|store| store.open(self.runtime))
            {
                Ok(spool) => Log::Spooling(Box::new(spool)),
                Err(error) => Log::Failed(error),
            };
            // Install the spool before awaiting I/O so timeout handling can
            // still discard it if the write future is cancelled.
            if let Log::Spooling(spool) = &mut self.log
                && let Err(error) = spool.write(&prefix).await
            {
                spool.discard().await;
                self.log = Log::Failed(error);
            }
        }
    }

    pub(super) async fn finish_timeout(mut self) -> String {
        // The timeout can cancel a spool write midway. Only the in-memory tail is reliable.
        if !matches!(self.log, Log::Failed(_)) {
            self.discard().await;
            self.log = Log::Failed("command timed out".into());
        }
        self.finish().await
    }

    pub(super) async fn finish(mut self) -> String {
        self.tail.finish_decoding();
        if self.tail.truncated() {
            self.start_log().await;
        }
        let (mut text, notice) = self.tail.finish();
        if let Some(notice) = notice {
            let log = match self.log {
                Log::Spooling(spool) => spool.publish().await,
                Log::Failed(error) => Err(error),
                Log::Prefix(_) => unreachable!("truncation starts the log"),
            };
            let suffix = match log {
                Ok(path) => format!("Full output: {}", path.display()),
                Err(error) => format!("Could not save the full output: {error}"),
            };
            if !text.ends_with('\n') {
                text.push('\n');
            }
            text.push_str(&format!("[{notice}. {suffix}]"));
        }
        text
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn empty(path: &Path) -> bool {
        std::fs::read_dir(path).unwrap().next().is_none()
    }

    #[tokio::test]
    async fn bash_log_saves_raw_output_only_on_overflow() {
        let parent = tempfile::tempdir().unwrap();
        let store = LogStore::new(parent.path(), LOG_QUOTA).unwrap();
        let mut capture = BashCapture::new(Ok(&store), &Runtime::Host);
        capture.push(b"short\n").await;
        assert_eq!(capture.finish().await, "short\n");
        assert!(empty(&store.host.as_ref().unwrap().published));
        assert!(empty(&store.host.as_ref().unwrap().staging));

        let mut capture = BashCapture::new(Ok(&store), &Runtime::Host);
        let mut original = b"first\x80\n".to_vec();
        original.extend_from_slice(&b"row\n".repeat(2_000));
        for chunk in original.chunks(319) {
            capture.push(chunk).await;
        }
        assert!(
            empty(&store.host.as_ref().unwrap().published),
            "partial log should not be visible"
        );
        let result = capture.finish().await;
        let path = result
            .strip_prefix(&("row\n".repeat(2_000) + "[Showing lines 2-2001 of 2001. Full output: "))
            .unwrap()
            .strip_suffix(']')
            .unwrap();
        assert_eq!(std::fs::read(path).unwrap(), original);
        assert!(empty(&store.host.as_ref().unwrap().staging));
        store.close().unwrap();
        assert!(!Path::new(path).exists());
    }

    #[tokio::test]
    async fn bash_log_reports_all_notice_variants_on_save_failure() {
        let reason = reason(io::Error::from_raw_os_error(libc::ENOSPC));
        let cases = [
            (b"\n".repeat(10_000), "Showing lines 8001-10000 of 10000"),
            (
                [
                    [[b'a'; 101].as_slice(), b"\n"].concat().repeat(9_999),
                    b"a".repeat(201),
                ]
                .concat(),
                "Showing lines 9501-10000 of 10000 (50.0KB limit)",
            ),
            (
                [b"\n".repeat(99), b"a".repeat(120 * 1024)].concat(),
                "Showing last 50.0KB of line 100 (line is 120.0KB)",
            ),
        ];
        let parent = tempfile::tempdir().unwrap();
        let store = LogStore::new(parent.path(), LOG_QUOTA).unwrap();
        for (input, notice) in cases {
            let mut failed = BashCapture::new(Err(&reason), &Runtime::Host);
            let mut saved = BashCapture::new(Ok(&store), &Runtime::Host);
            for chunk in input.chunks(4096) {
                failed.push(chunk).await;
                saved.push(chunk).await;
            }
            let failed = failed.finish().await;
            let saved = saved.finish().await;
            let suffix =
                format!("[{notice}. Could not save the full output: no space left on device]");
            let tail = failed.strip_suffix(&suffix).unwrap_or_else(|| {
                panic!("expected {suffix}, got {}", failed.lines().last().unwrap())
            });
            let prefix = format!("{tail}[{notice}. Full output: ");
            let path = saved
                .strip_prefix(&prefix)
                .unwrap()
                .strip_suffix(']')
                .unwrap();
            assert_eq!(std::fs::read(path).unwrap(), input);
        }
    }

    #[tokio::test]
    async fn timeout_keeps_the_tail_and_releases_the_partial_log() {
        let parent = tempfile::tempdir().unwrap();
        let store = LogStore::new(parent.path(), LOG_QUOTA).unwrap();
        let mut capture = BashCapture::new(Ok(&store), &Runtime::Host);
        capture.push(b"first\n").await;
        capture.push(&b"row\n".repeat(2_000)).await;
        assert!(store.used.load(Ordering::Relaxed) > 0);

        assert_eq!(
            capture.finish_timeout().await,
            "row\n".repeat(2_000)
                + "[Showing lines 2-2001 of 2001. Could not save the full output: command timed out]"
        );
        assert!(empty(&store.host.as_ref().unwrap().staging));
        assert!(empty(&store.host.as_ref().unwrap().published));
        assert_eq!(store.used.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn bash_log_publish_failure_discards_the_staged_file() {
        let parent = tempfile::tempdir().unwrap();
        let store = LogStore::new(parent.path(), LOG_QUOTA).unwrap();
        let mut capture = BashCapture::new(Ok(&store), &Runtime::Host);
        capture.push(&b"\n".repeat(2_001)).await;
        assert!(!empty(&store.host.as_ref().unwrap().staging));
        std::fs::remove_dir(&store.host.as_ref().unwrap().published).unwrap();

        let result = capture.finish().await;
        let notice = result.lines().last().unwrap();
        assert!(
            notice.starts_with("[Showing lines 2-2001 of 2001. Could not save the full output: ")
        );
        assert!(!notice.contains(&parent.path().display().to_string()));
        assert!(empty(&store.host.as_ref().unwrap().staging));
        assert_eq!(store.used.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn bash_log_quota_discards_partial_file_without_evicting_existing_logs() {
        let parent = tempfile::tempdir().unwrap();
        let store = LogStore::new(parent.path(), 4_500).unwrap();
        let mut first = BashCapture::new(Ok(&store), &Runtime::Host);
        let rows = b"\n".repeat(2_001);
        first.push(&rows).await;
        let first = first.finish().await;
        let path = first
            .split_once("Full output: ")
            .unwrap()
            .1
            .strip_suffix(']')
            .unwrap();

        let mut second = BashCapture::new(Ok(&store), &Runtime::Host);
        second.push(&rows).await;
        assert!(!empty(&store.host.as_ref().unwrap().staging));
        second.push(&[b'x'; 600]).await;
        second.push(b"new tail").await;
        let result = second.finish().await;
        assert!(result.ends_with("new tail\n[Showing lines 3-2002 of 2002. Could not save the full output: per-prompt log quota exceeded]"));
        assert!(empty(&store.host.as_ref().unwrap().staging));
        assert_eq!(std::fs::read(path).unwrap(), rows);
        assert_eq!(store.used.load(Ordering::Relaxed), 2_001);

        std::fs::remove_file(path).unwrap();
        let mut third = BashCapture::new(Ok(&store), &Runtime::Host);
        third.push(&rows).await;
        third.push(&[b'x'; 600]).await;
        let result = third.finish_timeout().await;
        assert!(result.ends_with("Could not save the full output: per-prompt log quota exceeded]"));
        assert!(empty(&store.host.as_ref().unwrap().published));
        assert!(empty(&store.host.as_ref().unwrap().staging));
    }
}
