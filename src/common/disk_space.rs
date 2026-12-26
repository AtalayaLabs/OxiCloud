//! Size and free space of the filesystem behind a path.

use std::path::{Path, PathBuf};
use std::time::Duration;

use tokio::sync::Semaphore;

/// Longest a request waits for the filesystem to answer.
const PROBE_TIMEOUT: Duration = Duration::from_secs(2);

/// One probe at a time: on a hung network mount the call never returns, and
/// each further request would otherwise strand another blocking thread.
static PROBE_SLOT: Semaphore = Semaphore::const_new(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiskSpace {
    pub total_bytes: u64,
    /// Space the server process may use, i.e. without root-reserved blocks.
    pub available_bytes: u64,
}

/// Blocking query; `None` (logged) when the filesystem cannot be read.
pub fn disk_space(path: &Path) -> Option<DiskSpace> {
    match fs2::statvfs(path) {
        Ok(stats) => Some(DiskSpace {
            total_bytes: stats.total_space(),
            available_bytes: stats.available_space(),
        }),
        Err(e) => {
            tracing::warn!("Failed to query disk space for {:?}: {}", path, e);
            None
        }
    }
}

/// [`disk_space`] for async callers: runs off the executor and gives up after
/// [`PROBE_TIMEOUT`]. A filesystem reporting a size of 0 (some FUSE mounts)
/// counts as unknown.
pub async fn probe_disk_space(path: PathBuf) -> Option<DiskSpace> {
    probe_with(&PROBE_SLOT, PROBE_TIMEOUT, move || disk_space(&path)).await
}

async fn probe_with(
    slot: &'static Semaphore,
    limit: Duration,
    query: impl FnOnce() -> Option<DiskSpace> + Send + 'static,
) -> Option<DiskSpace> {
    let probe = async {
        let permit = slot.acquire().await.ok()?;
        tokio::task::spawn_blocking(move || {
            // Held by the thread, not the request, so a timeout keeps it taken.
            let _permit = permit;
            query()
        })
        .await
        .ok()?
    };
    match tokio::time::timeout(limit, probe).await {
        Ok(space) => space.filter(|s| s.total_bytes > 0),
        Err(_) => {
            tracing::warn!("Disk space query did not answer within {:?}", limit);
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, mpsc};

    #[tokio::test]
    async fn reports_a_real_directory_and_nothing_on_error() {
        let dir = tempfile::tempdir().unwrap();
        let space = probe_disk_space(dir.path().to_path_buf()).await.unwrap();
        assert!(space.total_bytes >= space.available_bytes);

        // The empty path is an error on every platform.
        assert_eq!(probe_disk_space(PathBuf::new()).await, None);
    }

    #[tokio::test]
    async fn zero_sized_filesystem_is_unknown() {
        static SLOT: Semaphore = Semaphore::const_new(1);
        let zero = DiskSpace {
            total_bytes: 0,
            available_bytes: 0,
        };
        assert_eq!(
            probe_with(&SLOT, PROBE_TIMEOUT, move || Some(zero)).await,
            None
        );
    }

    /// A hung mount must cost one thread in total, not one per dashboard load.
    #[tokio::test]
    async fn hung_filesystem_times_out_and_blocks_further_probes() {
        static SLOT: Semaphore = Semaphore::const_new(1);
        let limit = Duration::from_millis(50);
        let (release, hang) = mpsc::channel::<()>();

        let hung = probe_with(&SLOT, limit, move || {
            let _ = hang.recv();
            None
        });
        assert_eq!(hung.await, None);

        let ran = Arc::new(AtomicBool::new(false));
        let flag = ran.clone();
        let second = probe_with(&SLOT, limit, move || {
            flag.store(true, Ordering::SeqCst);
            None
        });
        assert_eq!(second.await, None);
        assert!(!ran.load(Ordering::SeqCst), "second probe took a thread");
        drop(release);
    }
}
