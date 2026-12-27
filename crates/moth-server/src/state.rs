use std::{
    collections::HashMap,
    ops::{Deref, DerefMut},
    path::{Path, PathBuf},
    sync::{Arc, Mutex as StdMutex},
};

use serde::Serialize;
use sqlx::SqlitePool;
use tokio::sync::{Mutex, Semaphore};
use zip::ZipArchive;

use crate::config::Config;

const CBZ_ARCHIVE_CACHE_CAPACITY: usize = 2;

#[derive(Clone, Debug, PartialEq, Eq)]
struct CbzArchiveKey {
    path: PathBuf,
    file_size: u64,
    mtime_ns: i64,
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
    #[cfg(unix)]
    ctime_ns: i64,
}

impl CbzArchiveKey {
    fn from_metadata(source: &Path, metadata: &std::fs::Metadata) -> Self {
        let file_size = metadata.len();
        let mtime_ns = metadata
            .modified()
            .ok()
            .and_then(|value| value.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|value| value.as_nanos() as i64)
            .unwrap_or(0);
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let ctime_ns = metadata
                .ctime()
                .saturating_mul(1_000_000_000)
                .saturating_add(metadata.ctime_nsec());
            Self {
                path: source.to_path_buf(),
                file_size,
                mtime_ns,
                dev: metadata.dev(),
                ino: metadata.ino(),
                ctime_ns,
            }
        }
        #[cfg(not(unix))]
        {
            Self {
                path: source.to_path_buf(),
                file_size,
                mtime_ns,
            }
        }
    }
}

#[derive(Default)]
struct CbzCacheInner {
    generation: u64,
    entries: Vec<(CbzArchiveKey, ZipArchive<std::fs::File>)>,
}

/// Safe leased handle to a cached `ZipArchive<std::fs::File>`.
///
/// Returns the archive to `CbzArchiveCache` on drop so sequential page turns
/// and thumbnail bursts reuse the parsed ZIP Central Directory without any
/// `unsafe` metadata reconstruction.
pub struct CbzArchiveLease<'a> {
    cache: &'a CbzArchiveCache,
    key: Option<CbzArchiveKey>,
    generation: u64,
    archive: Option<ZipArchive<std::fs::File>>,
}

impl Deref for CbzArchiveLease<'_> {
    type Target = ZipArchive<std::fs::File>;

    fn deref(&self) -> &Self::Target {
        self.archive
            .as_ref()
            .expect("archive present until lease drops")
    }
}

impl DerefMut for CbzArchiveLease<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.archive
            .as_mut()
            .expect("archive present until lease drops")
    }
}

impl Drop for CbzArchiveLease<'_> {
    fn drop(&mut self) {
        if let (Some(key), Some(archive)) = (self.key.take(), self.archive.take()) {
            self.cache.put(self.generation, key, archive);
        }
    }
}

/// Tiny bounded cache of recently opened read-only CBZ `ZipArchive` handles.
///
/// Holds at most two idle archives so sequential page turns and thumbnail
/// drawer bursts do not re-parse the ZIP central directory on every request,
/// while avoiding any `unsafe` ZIP metadata assumptions.
#[derive(Default)]
pub struct CbzArchiveCache {
    inner: StdMutex<CbzCacheInner>,
}

impl CbzArchiveCache {
    pub fn open(&self, source: &Path) -> std::io::Result<CbzArchiveLease<'_>> {
        let metadata = std::fs::metadata(source)?;
        let key = CbzArchiveKey::from_metadata(source, &metadata);
        if let Some((generation, archive)) = self.take(&key) {
            return Ok(CbzArchiveLease {
                cache: self,
                key: Some(key),
                generation,
                archive: Some(archive),
            });
        }
        let generation = self
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .generation;
        let file = std::fs::File::open(source)?;
        let opened_meta = file.metadata()?;
        let opened_key = CbzArchiveKey::from_metadata(source, &opened_meta);
        let archive = ZipArchive::new(file).map_err(std::io::Error::other)?;
        Ok(CbzArchiveLease {
            cache: self,
            key: Some(opened_key),
            generation,
            archive: Some(archive),
        })
    }

    fn take(&self, key: &CbzArchiveKey) -> Option<(u64, ZipArchive<std::fs::File>)> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let pos = inner
            .entries
            .iter()
            .position(|(existing, _)| existing == key)?;
        let (_, archive) = inner.entries.remove(pos);
        Some((inner.generation, archive))
    }

    fn put(&self, generation: u64, key: CbzArchiveKey, archive: ZipArchive<std::fs::File>) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.generation != generation {
            return;
        }
        if let Some(pos) = inner
            .entries
            .iter()
            .position(|(existing, _)| existing == &key)
        {
            inner.entries.remove(pos);
        }
        inner.entries.push((key, archive));
        while inner.entries.len() > CBZ_ARCHIVE_CACHE_CAPACITY {
            inner.entries.remove(0);
        }
    }

    pub fn clear(&self) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.generation = inner.generation.wrapping_add(1);
        inner.entries.clear();
    }
}

/// Publish complete, rebuildable cache files without exposing partial writes.
pub(crate) fn write_cache(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let temp = path.with_extension(format!("{:016x}.tmp", rand::random::<u64>()));
    let result = (|| {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)?;
        file.write_all(bytes)?;
        drop(file);
        std::fs::rename(&temp, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    result
}

/// Progress of the single-root scan, surfaced through `GET /api/v1/scan/status`.
#[derive(Debug, Clone, Default, Serialize)]
pub struct ScanStatus {
    pub scanning: bool,
    pub discovery_complete: bool,
    pub processed: u64,
    pub total: u64,
    pub errors: u64,
    pub message: String,
}

#[derive(Clone)]
pub struct AppState {
    pub login_throttle: Arc<Mutex<crate::auth::LoginThrottle>>,
    pub login_verifications: Arc<Semaphore>,
    /// In-memory deduplication for asynchronous `sessions.last_used_at` updates
    /// so authenticated read-only requests never block on the single SQLite writer.
    pub session_last_used: Arc<StdMutex<HashMap<String, i64>>>,
    pub config: Config,
    pub db: SqlitePool,
    pub read_db: SqlitePool,
    pub scan_status: Arc<Mutex<ScanStatus>>,
    pub(crate) hidden_shelves: Arc<Mutex<Option<Arc<Vec<String>>>>>,
    /// Conversion jobs are keyed by content version rather than publication
    /// id so duplicate files share one generated EPUB and one in-flight task.
    pub conversion_jobs: Arc<Mutex<HashMap<String, ConversionState>>>,
    /// Limit concurrent MOBI conversion tasks to bound CPU and memory usage.
    pub conversion_tasks: Arc<Semaphore>,
    /// Bounds concurrent image decoding and encoding across cover and CBZ
    /// thumbnail requests. One permit covers source reads through cache writes.
    pub image_tasks: Arc<Semaphore>,
    /// Serialize dimension cache rebuilds, including duplicate requests.
    pub dimension_tasks: Arc<Semaphore>,
    /// Serialize on-demand TXT encoding cache builds so concurrent requests
    /// share one decode and chapter-index update.
    pub txt_tasks: Arc<Semaphore>,
    /// Limit active ZIP decompression streams so several readers cannot keep
    /// one blocking worker and a large compressed page alive indefinitely.
    pub page_streams: Arc<Semaphore>,
    /// Bounded cache of recently opened read-only CBZ archives.
    pub cbz_archives: Arc<CbzArchiveCache>,
}

impl AppState {
    pub fn new(config: Config, db: SqlitePool) -> Self {
        Self::with_pools(
            config,
            crate::db::DbPools {
                read: db.clone(),
                write: db,
            },
        )
    }

    pub fn with_pools(config: Config, pools: crate::db::DbPools) -> Self {
        Self {
            login_throttle: Arc::new(Mutex::new(crate::auth::LoginThrottle::default())),
            login_verifications: Arc::new(Semaphore::new(1)),
            session_last_used: Arc::new(StdMutex::new(HashMap::new())),
            config,
            db: pools.write,
            read_db: pools.read,
            scan_status: Arc::new(Mutex::new(ScanStatus::default())),
            hidden_shelves: Arc::new(Mutex::new(None)),
            conversion_jobs: Arc::new(Mutex::new(HashMap::new())),
            conversion_tasks: Arc::new(Semaphore::new(1)),
            image_tasks: Arc::new(Semaphore::new(1)),
            dimension_tasks: Arc::new(Semaphore::new(1)),
            txt_tasks: Arc::new(Semaphore::new(1)),
            page_streams: Arc::new(Semaphore::new(2)),
            cbz_archives: Arc::new(CbzArchiveCache::default()),
        }
    }

    /// Directory holding generated cover thumbnails.
    pub fn covers_dir(&self) -> std::path::PathBuf {
        self.config.data_dir.join("covers")
    }

    pub fn cover_path(&self, version: &str) -> std::path::PathBuf {
        self.covers_dir().join(format!("{version}.jpg"))
    }

    /// Directory holding generated CBZ page thumbnails.
    pub fn thumbnails_dir(&self, version: &str) -> std::path::PathBuf {
        self.config.data_dir.join("thumbnails").join(version)
    }

    pub fn thumbnail_path(&self, version: &str, page: i64) -> std::path::PathBuf {
        self.thumbnails_dir(version).join(format!("{page}.jpg"))
    }

    pub fn page_dimensions_path(&self, version: &str) -> std::path::PathBuf {
        self.config
            .data_dir
            .join("page-dimensions")
            .join(format!("{version}-v1.json"))
    }

    pub fn txt_dir(&self, version: &str, encoding: &str) -> std::path::PathBuf {
        self.config
            .data_dir
            .join("txt")
            .join(version)
            .join(encoding)
    }

    pub fn mobi_dir(&self, version: &str) -> std::path::PathBuf {
        self.config
            .data_dir
            .join("mobi")
            .join(version)
            .join("mobi-epub-v2")
    }
}

#[derive(Debug, Clone)]
pub enum ConversionState {
    Preparing,
    Ready,
    Failed(String),
}
