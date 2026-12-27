//! Filesystem-first indexing for one read-only book root.

use std::{
    collections::{HashMap, HashSet},
    fs::Metadata,
    io::{self, Cursor},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use axum::{
    Json,
    extract::{Query, State},
};
use image::{ImageReader, Limits, codecs::jpeg::JpegEncoder};
use moth_format::{BookFormat, Cover, Page, ParseError};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::{Row, SqlitePool};
use tokio::sync::mpsc;

use crate::{
    auth::Authenticated,
    error::AppError,
    state::{AppState, ScanStatus},
};

const COVER_MAX_EDGE: u32 = 640;
const COVER_MAX_BYTES: usize = 16 * 1024 * 1024;
const COVER_MAX_ALLOC: u64 = 64 * 1024 * 1024;
const COVER_MAX_DIMENSION: u32 = 8192;
const COVER_MAX_PIXELS: u64 = 16_000_000;

struct IndexedPublication {
    title: String,
    author: Option<String>,
    cover: Option<Cover>,
    cover_error: Option<String>,
    pages: Vec<Page>,
    text_index: Option<moth_format::txt::TextIndex>,
}

fn parse_index(
    path: &Path,
    format: BookFormat,
    txt_cache_target: Option<&Path>,
) -> Result<IndexedPublication, ParseError> {
    let fallback_title = || {
        path.file_stem()
            .map(|value| value.to_string_lossy().into_owned())
            .unwrap_or_else(|| "未命名".to_owned())
    };
    match format {
        BookFormat::Epub => {
            let metadata = moth_format::epub::parse_metadata(path)?;
            Ok(IndexedPublication {
                title: if metadata.title.trim().is_empty() {
                    fallback_title()
                } else {
                    metadata.title
                },
                author: metadata.author,
                cover: metadata.cover,
                cover_error: metadata.cover_error,
                pages: Vec::new(),
                text_index: None,
            })
        }
        BookFormat::Mobi => {
            let metadata = moth_format::mobi::parse_metadata(path)?;
            Ok(IndexedPublication {
                title: if metadata.title.trim().is_empty() {
                    fallback_title()
                } else {
                    metadata.title
                },
                author: metadata.author,
                cover: metadata.cover,
                cover_error: metadata.cover_error,
                pages: Vec::new(),
                text_index: None,
            })
        }
        BookFormat::Txt => {
            let target = txt_cache_target.ok_or_else(|| {
                ParseError::Io(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "TXT cache target is required",
                ))
            })?;
            let index = moth_format::txt::write_indexed_cache(path, None, target)?;
            // The first heading is a chapter, not the book. The filename is
            // the name a person already uses for the file.
            Ok(IndexedPublication {
                title: fallback_title(),
                author: None,
                cover: None,
                cover_error: None,
                pages: Vec::new(),
                text_index: Some(index),
            })
        }
        BookFormat::Cbz => {
            let index = moth_format::cbz::parse(path)?;
            Ok(IndexedPublication {
                title: fallback_title(),
                author: None,
                cover: index.cover,
                cover_error: index.cover_error,
                pages: index.pages,
                text_index: None,
            })
        }
    }
}

#[derive(Debug, Serialize)]
pub struct DirectorySummary {
    pub name: String,
    pub path: String,
    pub child_directory_count: i64,
    pub publication_count: i64,
}

#[derive(Debug, Serialize)]
pub struct BrowseResponse {
    pub path: String,
    pub breadcrumbs: Vec<Breadcrumb>,
    pub directories: Vec<DirectorySummary>,
    pub publications: Vec<crate::books::PublicationSummary>,
    pub publication_count: i64,
    pub directory_count: i64,
}

#[derive(Debug, Serialize)]
pub struct Breadcrumb {
    pub name: String,
    pub path: String,
}

#[derive(Debug, Deserialize)]
pub struct BrowseQuery {
    pub path: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
pub struct SearchQuery {
    pub q: Option<String>,
    pub include_hidden: Option<bool>,
    pub kind: Option<String>,
    pub offset: Option<i64>,
    pub limit: Option<i64>,
}

#[derive(Debug, Serialize)]
pub struct SearchDirectoryItem {
    pub name: String,
    pub path: String,
    pub parent_path: Option<String>,
    pub child_directory_count: i64,
    pub publication_count: i64,
}

#[derive(Debug, Serialize)]
pub struct SearchGroup<T> {
    pub items: Vec<T>,
    pub total: i64,
    pub has_more: bool,
}

#[derive(Debug, Serialize)]
pub struct SearchResponse {
    pub shelves: SearchGroup<SearchDirectoryItem>,
    pub series: SearchGroup<SearchDirectoryItem>,
    pub books: SearchGroup<crate::books::PublicationSummary>,
}

pub async fn browse(
    State(state): State<AppState>,
    _user: Authenticated,
    Query(query): Query<BrowseQuery>,
) -> Result<Json<BrowseResponse>, AppError> {
    let root_exists: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM directories WHERE relative_path='')")
            .fetch_one(&state.read_db)
            .await?;
    if !root_exists {
        ensure_directory(&state.db, Path::new("")).await?;
    }
    let path = normalize_relative(query.path.as_deref().unwrap_or(""))?;
    let directory_id: i64 =
        sqlx::query_scalar("SELECT id FROM directories WHERE relative_path = ?")
            .bind(&path)
            .fetch_optional(&state.read_db)
            .await?
            .ok_or(AppError::NotFound)?;
    let directories = sqlx::query(
        "SELECT d.name, d.relative_path AS path,
                (SELECT COUNT(*) FROM directories child WHERE child.parent_id=d.id) AS child_directory_count,
                COUNT(p.id) AS publication_count
         FROM directories d LEFT JOIN publications p ON p.directory_id = d.id
         WHERE d.parent_id = ? GROUP BY d.id ORDER BY d.name COLLATE NOCASE",
    )
    .bind(directory_id)
    .fetch_all(&state.read_db)
    .await?
    .into_iter()
    .map(|row| {
        Ok(DirectorySummary {
            name: row.try_get("name")?,
            path: row.try_get("path")?,
            child_directory_count: row.try_get("child_directory_count")?,
            publication_count: row.try_get("publication_count")?,
        })
    })
    .collect::<Result<Vec<_>, sqlx::Error>>()?;
    let publications =
        crate::books::fetch_publications(&state.read_db, Some(directory_id), Some("filename"))
            .await?;
    let publication_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM publications")
        .fetch_one(&state.read_db)
        .await?;
    let directory_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM directories WHERE relative_path <> ''")
            .fetch_one(&state.read_db)
            .await?;
    Ok(Json(BrowseResponse {
        path: path.clone(),
        breadcrumbs: breadcrumbs(&path),
        directories,
        publications,
        publication_count,
        directory_count,
    }))
}

pub async fn search(
    State(state): State<AppState>,
    _user: Authenticated,
    Query(query): Query<SearchQuery>,
) -> Result<Json<SearchResponse>, AppError> {
    let query_text = query.q.unwrap_or_default().trim().to_owned();
    let offset = query.offset.unwrap_or(0).max(0);
    let limit = query.limit.unwrap_or(20).clamp(1, 100);
    let include_hidden = query.include_hidden.unwrap_or(false);
    let kind = match query.kind.as_deref().unwrap_or("all") {
        "shelf" => "shelves",
        "book" => "books",
        value => value,
    };
    if !matches!(kind, "all" | "shelves" | "series" | "books") {
        return Err(AppError::Validation(
            "kind must be all, shelves, series, books, shelf, or book".to_owned(),
        ));
    }
    if query_text.is_empty() {
        return Ok(Json(SearchResponse {
            shelves: SearchGroup {
                items: Vec::new(),
                total: 0,
                has_more: false,
            },
            series: SearchGroup {
                items: Vec::new(),
                total: 0,
                has_more: false,
            },
            books: SearchGroup {
                items: Vec::new(),
                total: 0,
                has_more: false,
            },
        }));
    }

    let hidden_paths = if include_hidden {
        std::sync::Arc::new(Vec::new())
    } else {
        hidden_shelf_snapshot(&state, false).await?
    };
    let (shelves, series, books) = tokio::join!(
        async {
            if matches!(kind, "all" | "shelves") {
                search_directories(
                    &state.read_db,
                    &query_text,
                    &hidden_paths,
                    true,
                    offset,
                    limit,
                )
                .await
            } else {
                Ok(SearchGroup {
                    items: Vec::new(),
                    total: 0,
                    has_more: false,
                })
            }
        },
        async {
            if matches!(kind, "all" | "series") {
                search_directories(
                    &state.read_db,
                    &query_text,
                    &hidden_paths,
                    false,
                    offset,
                    limit,
                )
                .await
            } else {
                Ok(SearchGroup {
                    items: Vec::new(),
                    total: 0,
                    has_more: false,
                })
            }
        },
        async {
            if matches!(kind, "all" | "books") {
                search_books(&state.read_db, &query_text, &hidden_paths, offset, limit).await
            } else {
                Ok(SearchGroup {
                    items: Vec::new(),
                    total: 0,
                    has_more: false,
                })
            }
        },
    );
    Ok(Json(SearchResponse {
        shelves: shelves?,
        series: series?,
        books: books?,
    }))
}

pub(crate) async fn hidden_shelf_snapshot(
    state: &AppState,
    refresh: bool,
) -> Result<std::sync::Arc<Vec<String>>, AppError> {
    let mut snapshot = state.hidden_shelves.lock().await;
    if !refresh && let Some(paths) = snapshot.as_ref() {
        return Ok(paths.clone());
    }
    let paths =
        std::sync::Arc::new(hidden_shelf_paths(&state.read_db, &state.config.books_dir).await?);
    *snapshot = Some(paths.clone());
    Ok(paths)
}

pub(crate) async fn hidden_shelf_paths(
    db: &SqlitePool,
    books_root: &Path,
) -> Result<Vec<String>, AppError> {
    let paths: Vec<String> = sqlx::query_scalar(
        "SELECT relative_path FROM directories WHERE parent_id=(SELECT id FROM directories WHERE relative_path='')",
    )
    .fetch_all(db)
    .await?;
    let hidden = hidden_shelf_set(books_root, paths.clone()).await?;
    Ok(paths
        .into_iter()
        .filter(|path| hidden.contains(path))
        .collect())
}

pub(crate) async fn hidden_shelf_set(
    books_root: &Path,
    paths: Vec<String>,
) -> Result<HashSet<String>, AppError> {
    if paths.is_empty() {
        return Ok(HashSet::new());
    }
    let root = books_root.to_path_buf();
    tokio::task::spawn_blocking(move || {
        paths
            .into_iter()
            .filter(|path| root.join(path).join("hide").is_file())
            .collect()
    })
    .await
    .map_err(|error| AppError::Io(std::io::Error::other(error)))
}

fn hidden_sql(path_column: &str, hidden_paths: &[String]) -> (String, Vec<String>) {
    let mut sql = String::new();
    let mut binds = Vec::new();
    for hidden in hidden_paths {
        sql.push_str(&format!(
            " AND NOT ({path_column}=? OR substr({path_column},1,length(?) + 1)=? || '/')"
        ));
        binds.extend([hidden.clone(), hidden.clone(), hidden.clone()]);
    }
    (sql, binds)
}

fn fts5_trigram_query(query_text: &str) -> Option<String> {
    if query_text.chars().count() < 3 || query_text.contains('\0') {
        return None;
    }
    Some(format!("\"{}\"", query_text.replace('"', "\"\"")))
}

async fn search_directories(
    db: &SqlitePool,
    query_text: &str,
    hidden_paths: &[String],
    shelves: bool,
    offset: i64,
    limit: i64,
) -> Result<SearchGroup<SearchDirectoryItem>, AppError> {
    let parent_clause = if shelves {
        "d.parent_id=(SELECT id FROM directories WHERE relative_path='')"
    } else {
        "d.parent_id IN (SELECT id FROM directories WHERE parent_id=(SELECT id FROM directories WHERE relative_path=''))"
    };
    let (hidden_clause, hidden_binds) = hidden_sql("d.relative_path", hidden_paths);
    let fts_query = fts5_trigram_query(query_text);
    let (from, where_clause) = if fts_query.is_some() {
        (
            "FROM directories_fts f JOIN directories d ON d.id=f.rowid LEFT JOIN directories parent ON parent.id=d.parent_id",
            format!("WHERE directories_fts MATCH ? AND {parent_clause}{hidden_clause}"),
        )
    } else {
        (
            "FROM directories d LEFT JOIN directories parent ON parent.id=d.parent_id",
            format!("WHERE {parent_clause} AND instr(lower(d.name), lower(?)) > 0{hidden_clause}"),
        )
    };
    let match_bind = fts_query.as_deref().unwrap_or(query_text);

    let data_sql = format!(
        "SELECT d.name,d.relative_path AS path,parent.relative_path AS parent_path,
                (SELECT COUNT(*) FROM directories child WHERE child.parent_id=d.id) AS child_directory_count,
                (SELECT COUNT(*) FROM publications p WHERE p.directory_id=d.id) AS publication_count,
                COUNT(*) OVER() AS total_count
         {from} {where_clause}
         ORDER BY CASE WHEN lower(d.name)=lower(?) THEN 0 WHEN substr(lower(d.name),1,length(lower(?)))=lower(?) THEN 1 ELSE 2 END,
                  d.name COLLATE NOCASE,d.relative_path COLLATE NOCASE,d.id LIMIT ? OFFSET ?"
    );
    let mut data_query = sqlx::query(&data_sql).bind(match_bind);
    for bind in &hidden_binds {
        data_query = data_query.bind(bind);
    }
    data_query = data_query
        .bind(query_text)
        .bind(query_text)
        .bind(query_text);
    let rows = data_query.bind(limit).bind(offset).fetch_all(db).await?;
    let total = if let Some(first) = rows.first() {
        first.try_get::<i64, _>("total_count")?
    } else if offset == 0 {
        0
    } else {
        let total_sql = format!("SELECT COUNT(*) {from} {where_clause}");
        let mut total_query = sqlx::query_scalar::<_, i64>(&total_sql).bind(match_bind);
        for bind in &hidden_binds {
            total_query = total_query.bind(bind);
        }
        total_query.fetch_one(db).await?
    };
    let items = rows
        .into_iter()
        .map(|row| {
            Ok(SearchDirectoryItem {
                name: row.try_get("name")?,
                path: row.try_get("path")?,
                parent_path: row.try_get("parent_path")?,
                child_directory_count: row.try_get("child_directory_count")?,
                publication_count: row.try_get("publication_count")?,
            })
        })
        .collect::<Result<Vec<_>, sqlx::Error>>()?;
    Ok(SearchGroup {
        has_more: offset.saturating_add(items.len() as i64) < total,
        items,
        total,
    })
}

async fn search_books(
    db: &SqlitePool,
    query_text: &str,
    hidden_paths: &[String],
    offset: i64,
    limit: i64,
) -> Result<SearchGroup<crate::books::PublicationSummary>, AppError> {
    let (hidden_clause, hidden_binds) = hidden_sql("d.relative_path", hidden_paths);
    let fts_query = fts5_trigram_query(query_text);
    let (from, where_clause) = if fts_query.is_some() {
        (
            "FROM publications_fts f JOIN publications p ON p.id=f.rowid JOIN directories d ON d.id=p.directory_id LEFT JOIN reading_progress r ON r.publication_id=p.id",
            format!("WHERE publications_fts MATCH ?{hidden_clause}"),
        )
    } else {
        (
            "FROM publications p JOIN directories d ON d.id=p.directory_id LEFT JOIN reading_progress r ON r.publication_id=p.id",
            format!(
                "WHERE (instr(lower(p.title), lower(?)) > 0 OR instr(lower(p.filename), lower(?)) > 0 OR instr(lower(COALESCE(p.author, '')), lower(?)) > 0){hidden_clause}"
            ),
        )
    };
    let data_sql = format!(
        "SELECT p.id,p.title,p.author,p.format,p.sha256,p.file_size,p.filename,p.parse_status,p.has_cover,d.relative_path,COALESCE(r.progress,0.0) AS progress,
                COUNT(*) OVER() AS total_count
         {from} {where_clause}
         ORDER BY CASE WHEN lower(p.title)=lower(?) OR lower(p.filename)=lower(?) THEN 0
                       WHEN substr(lower(p.title),1,length(lower(?)))=lower(?)
                         OR substr(lower(p.filename),1,length(lower(?)))=lower(?) THEN 1 ELSE 2 END,
                  p.title COLLATE NOCASE,p.filename COLLATE NOCASE,d.relative_path COLLATE NOCASE,p.id LIMIT ? OFFSET ?"
    );
    let mut data_query = sqlx::query(&data_sql);
    if let Some(ref fts) = fts_query {
        data_query = data_query.bind(fts);
    } else {
        data_query = data_query
            .bind(query_text)
            .bind(query_text)
            .bind(query_text);
    }
    for bind in &hidden_binds {
        data_query = data_query.bind(bind);
    }
    data_query = data_query
        .bind(query_text)
        .bind(query_text)
        .bind(query_text)
        .bind(query_text)
        .bind(query_text)
        .bind(query_text);
    let rows = data_query.bind(limit).bind(offset).fetch_all(db).await?;
    let total = if let Some(first) = rows.first() {
        first.try_get::<i64, _>("total_count")?
    } else if offset == 0 {
        0
    } else {
        let total_sql = format!("SELECT COUNT(*) {from} {where_clause}");
        let mut total_query = sqlx::query_scalar::<_, i64>(&total_sql);
        if let Some(ref fts) = fts_query {
            total_query = total_query.bind(fts);
        } else {
            total_query = total_query
                .bind(query_text)
                .bind(query_text)
                .bind(query_text);
        }
        for bind in &hidden_binds {
            total_query = total_query.bind(bind);
        }
        total_query.fetch_one(db).await?
    };
    let items = rows
        .iter()
        .map(crate::books::summary_from_row)
        .collect::<Result<Vec<_>, sqlx::Error>>()?;
    Ok(SearchGroup {
        has_more: offset.saturating_add(items.len() as i64) < total,
        items,
        total,
    })
}

pub async fn start_scan(
    State(state): State<AppState>,
    _user: Authenticated,
) -> Result<(), AppError> {
    start_scan_on(&state, true).await
}

pub async fn scan_status(
    State(state): State<AppState>,
    _user: Authenticated,
) -> Result<Json<ScanStatus>, AppError> {
    Ok(Json(state.scan_status.lock().await.clone()))
}

async fn start_scan_on(state: &AppState, retry_failed: bool) -> Result<(), AppError> {
    {
        let mut status = state.scan_status.lock().await;
        if status.scanning {
            return Err(AppError::Conflict {
                code: "scan_in_progress",
                message: "书库扫描正在进行",
            });
        }
        *status = ScanStatus {
            scanning: true,
            ..ScanStatus::default()
        };
    }
    let cloned = state.clone();
    tokio::spawn(async move {
        let result = run_scan(&cloned, retry_failed).await;
        *cloned.hidden_shelves.lock().await = None;
        let mut status = cloned.scan_status.lock().await;
        status.scanning = false;
        if let Err(error) = result {
            status.message = error.to_string();
        }
    });
    Ok(())
}

pub async fn start_initial_scan(state: &AppState) -> Result<(), AppError> {
    ensure_directory(&state.db, Path::new("")).await?;
    start_scan_on(state, false).await
}

async fn run_scan(state: &AppState, retry_failed: bool) -> Result<(), AppError> {
    let root = state.config.books_dir.clone();
    let (sender, mut receiver) = mpsc::channel(32);
    let discovery = tokio::task::spawn_blocking(move || discover_files(&root, sender));
    let mut complete = true;
    let mut processed = 0_u64;
    let mut dir_cache: HashMap<String, i64> = HashMap::new();
    while let Some(item) = receiver.recv().await {
        match item {
            Discovered::Directory(directory) => {
                let root = &state.config.books_dir;
                if !tokio::fs::metadata(&directory)
                    .await
                    .is_ok_and(|meta| meta.is_dir())
                {
                    complete = false;
                    state.scan_status.lock().await.message =
                        format!("扫描期间目录消失：{}", directory.display());
                    continue;
                }
                let relative = directory.strip_prefix(root).map_err(|_| {
                    AppError::Validation("directory is outside book root".to_owned())
                })?;
                if let Err(error) =
                    ensure_directory_cached(&state.db, relative, &mut dir_cache).await
                {
                    complete = false;
                    state.scan_status.lock().await.message = error.to_string();
                }
            }
            Discovered::File(file) => {
                match index_file(state, &file, retry_failed, &mut dir_cache).await {
                    Ok(Some(error)) => {
                        let mut status = state.scan_status.lock().await;
                        status.errors += 1;
                        status.message = error;
                    }
                    Ok(None) => {}
                    Err(error) => {
                        tracing::warn!(path = %file.display(), %error, "publication indexing failed");
                        complete = false;
                        let mut status = state.scan_status.lock().await;
                        status.errors += 1;
                        status.message = error.to_string();
                    }
                }
                processed += 1;
                let mut status = state.scan_status.lock().await;
                status.processed = processed;
                status.total = processed;
            }
        }
    }
    let discovery_complete = discovery
        .await
        .map_err(|error| AppError::Io(std::io::Error::other(error)))?;
    complete &= discovery_complete;
    {
        let mut status = state.scan_status.lock().await;
        status.total = processed;
        status.discovery_complete = discovery_complete;
        if !discovery_complete {
            status.message = "扫描未完整完成，已保留现有索引".to_owned();
        }
    }
    // The root may disappear after discovery has sent its last entry but
    // before the database cleanup starts. Treat that race as an incomplete
    // scan so a transient NAS outage can never prune the existing index.
    if complete
        && !tokio::fs::metadata(&state.config.books_dir)
            .await
            .is_ok_and(|meta| meta.is_dir())
    {
        complete = false;
        state.scan_status.lock().await.message =
            "扫描期间书库目录不可用，已保留现有索引".to_owned();
    }
    if complete {
        if let Err(error) = prune_removed(state, |path| std::fs::metadata(path)).await {
            let mut status = state.scan_status.lock().await;
            status.errors += 1;
            status.message = format!("无法核验待清理路径，已保留现有索引：{error}");
            return Ok(());
        }
        prune_derived_caches(state).await?;
    }
    Ok(())
}

#[cfg(test)]
struct Collected {
    files: Vec<PathBuf>,
    directories: Vec<PathBuf>,
    complete: bool,
}

#[cfg(test)]
fn collect_files(root: &Path) -> Collected {
    let mut files = Vec::new();
    let mut directories = Vec::new();
    let mut complete = true;
    if !root.is_dir() {
        return Collected {
            files,
            directories,
            complete: false,
        };
    }
    directories.push(root.to_path_buf());
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(_) => {
                complete = false;
                continue;
            }
        };
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(_) => {
                    complete = false;
                    continue;
                }
            };
            let path = entry.path();
            match entry.file_type() {
                Ok(file_type) if file_type.is_dir() => {
                    directories.push(path.clone());
                    stack.push(path);
                }
                Ok(file_type) if file_type.is_file() && BookFormat::from_path(&path).is_some() => {
                    files.push(path)
                }
                Ok(_) => {}
                Err(_) => complete = false,
            }
        }
    }
    files.sort();
    directories.sort();
    Collected {
        files,
        directories,
        complete,
    }
}

async fn index_file(
    state: &AppState,
    path: &Path,
    retry_failed: bool,
    dir_cache: &mut HashMap<String, i64>,
) -> Result<Option<String>, AppError> {
    let root = &state.config.books_dir;
    let relative = path
        .strip_prefix(root)
        .map_err(|_| AppError::Validation("file is outside book root".to_owned()))?
        .to_string_lossy()
        .replace('\\', "/");
    let metadata = tokio::fs::metadata(path).await?;
    let size = i64::try_from(metadata.len()).unwrap_or(i64::MAX);
    let mtime = metadata
        .modified()
        .ok()
        .and_then(|value| value.duration_since(UNIX_EPOCH).ok())
        .map(|value| value.as_nanos() as i64)
        .unwrap_or(0);
    let format = BookFormat::from_path(path)
        .ok_or_else(|| AppError::Validation("unsupported publication".to_owned()))?;
    let existing = sqlx::query(
        "SELECT id,sha256,file_size,mtime_ns,format,parse_status FROM publications WHERE relative_path=?",
    )
    .bind(&relative)
    .fetch_optional(&state.read_db)
    .await?;
    if let Some(row) = existing {
        let id: i64 = row.try_get("id")?;
        let reparse = retry_failed && row.try_get::<String, _>("parse_status")? == "error";
        if !reparse
            && row.try_get::<i64, _>("file_size")? == size
            && row.try_get::<i64, _>("mtime_ns")? == mtime
            && row.try_get::<String, _>("format")? == format.as_str()
        {
            return Ok(None);
        }
        let hash = hash_file_async(path).await?;
        let directory = ensure_directory_cached(
            &state.db,
            Path::new(&relative).parent().unwrap_or(Path::new("")),
            dir_cache,
        )
        .await?;
        if !reparse && row.try_get::<String, _>("sha256")? == hash {
            sqlx::query(
                "UPDATE publications SET directory_id=?,filename=?,file_size=?,mtime_ns=?,updated_at=? WHERE id=?",
            )
            .bind(directory)
            .bind(
                path.file_name()
                    .map(|value| value.to_string_lossy().into_owned())
                    .unwrap_or_default(),
            )
            .bind(size)
            .bind(mtime)
            .bind(now_unix())
            .bind(id)
            .execute(&state.db)
            .await?;
            return Ok(None);
        }
        return store_publication(
            state, id, directory, &relative, path, format, hash, size, mtime,
        )
        .await;
    }
    let hash = hash_file_async(path).await?;
    let candidates = sqlx::query(
        "SELECT id,relative_path,parse_status FROM publications WHERE sha256=? AND file_size=? AND format=? AND relative_path<>?",
    )
    .bind(&hash)
    .bind(size)
    .bind(format.as_str())
    .bind(&relative)
    .fetch_all(&state.read_db)
    .await?;
    // A moved file leaves its old row behind until the scan completes. Reuse
    // that row only when exactly one matching candidate is currently absent;
    // live candidates represent real duplicate files and must keep separate
    // publication IDs.
    let mut missing_candidates = Vec::new();
    for candidate in &candidates {
        let candidate_path: String = candidate.try_get("relative_path")?;
        let source = root.join(&candidate_path);
        if !source_matches(
            &source,
            tokio::fs::metadata(&source).await,
            Metadata::is_file,
        )? {
            missing_candidates.push(candidate);
        }
    }
    let directory = ensure_directory_cached(
        &state.db,
        Path::new(&relative).parent().unwrap_or(Path::new("")),
        dir_cache,
    )
    .await?;
    if missing_candidates.len() == 1 {
        let id: i64 = missing_candidates[0].try_get("id")?;
        let parse_status: String = missing_candidates[0].try_get("parse_status")?;
        if parse_status == "ok" {
            let filename = path
                .file_name()
                .map(|value| value.to_string_lossy().into_owned())
                .unwrap_or_default();
            if matches!(format, BookFormat::Txt | BookFormat::Cbz) {
                let title = path
                    .file_stem()
                    .map(|value| value.to_string_lossy().into_owned())
                    .filter(|stem| !stem.trim().is_empty())
                    .unwrap_or_else(|| "未命名".to_owned());
                sqlx::query(
                    "UPDATE publications SET directory_id=?,relative_path=?,filename=?,title=?,mtime_ns=?,updated_at=? WHERE id=?",
                )
                .bind(directory)
                .bind(&relative)
                .bind(&filename)
                .bind(&title)
                .bind(mtime)
                .bind(now_unix())
                .bind(id)
                .execute(&state.db)
                .await?;
            } else {
                sqlx::query(
                    "UPDATE publications SET directory_id=?,relative_path=?,filename=?,mtime_ns=?,updated_at=? WHERE id=?",
                )
                .bind(directory)
                .bind(&relative)
                .bind(&filename)
                .bind(mtime)
                .bind(now_unix())
                .bind(id)
                .execute(&state.db)
                .await?;
            }
            return Ok(None);
        }
        return store_publication(
            state, id, directory, &relative, path, format, hash, size, mtime,
        )
        .await;
    }
    store_publication(
        state, 0, directory, &relative, path, format, hash, size, mtime,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn store_publication(
    state: &AppState,
    id: i64,
    directory_id: i64,
    relative: &str,
    path: &Path,
    format: BookFormat,
    hash: String,
    size: i64,
    mtime: i64,
) -> Result<Option<String>, AppError> {
    let cache_version = crate::books::content_version(&hash, format.as_str(), None);
    let txt_cache_target = (format == BookFormat::Txt)
        .then(|| state.txt_dir(&cache_version, "auto").join("book.utf8"));
    let txt_cache_for_stamp = txt_cache_target.clone();
    // Parsing reads the cover. The blocking task owns its permit through the
    // cache write, including when the awaiting scan future is cancelled.
    let permit = if format == BookFormat::Txt {
        None
    } else {
        Some(
            state
                .image_tasks
                .clone()
                .acquire_owned()
                .await
                .map_err(|error| AppError::Io(std::io::Error::other(error)))?,
        )
    };
    let parsed = tokio::task::spawn_blocking({
        let path = path.to_owned();
        let state = state.clone();
        move || {
            let _permit = permit;
            parse_index(&path, format, txt_cache_target.as_deref()).map(|mut book| {
                let mut has_cover = false;
                if let Some(cover) = book.cover.take() {
                    let result = write_cover(&state, &cache_version, cover.data);
                    has_cover = result.written;
                    if let Some(error) = result.error {
                        book.cover_error = Some(append_error(book.cover_error, error));
                    }
                }
                (book, has_cover)
            })
        }
    })
    .await
    .map_err(|error| AppError::Io(std::io::Error::other(error)))?;
    let incomplete = matches!(&parsed, Err(ParseError::Io(_)));
    let now = now_unix();
    let (title, author, has_cover, pages, parse_error, text_index, parsed_ok) = match parsed {
        Ok((book, has_cover)) => (
            book.title,
            book.author,
            has_cover,
            book.pages,
            book.cover_error,
            book.text_index,
            true,
        ),
        Err(error) => (
            path.file_stem()
                .map(|value| value.to_string_lossy().into_owned())
                .unwrap_or_else(|| "未命名".to_owned()),
            None,
            false,
            Vec::new(),
            Some(error.to_string()),
            None,
            false,
        ),
    };
    let status = if parsed_ok { "ok" } else { "error" };
    // Keep the publication row and its derived indexes in one SQLite
    // transaction. This avoids exposing a half-written chapter/page list to
    // readers and turns hundreds of individual commits into one bounded
    // batch per publication.
    let mut tx = state.db.begin().await?;
    let publication_id = if id == 0 {
        sqlx::query_scalar::<_, i64>("INSERT INTO publications (directory_id,relative_path,filename,format,title,author,file_size,mtime_ns,sha256,has_cover,parse_status,parse_error,added_at,updated_at) VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?) RETURNING id")
            .bind(directory_id).bind(relative).bind(path.file_name().map(|v| v.to_string_lossy().into_owned()).unwrap_or_default()).bind(format.as_str()).bind(&title).bind(&author).bind(size).bind(mtime).bind(&hash).bind(has_cover).bind(status).bind(&parse_error).bind(now).bind(now).fetch_one(&mut *tx).await?
    } else {
        sqlx::query("UPDATE publications SET directory_id=?,relative_path=?,filename=?,format=?,title=?,author=?,file_size=?,mtime_ns=?,sha256=?,has_cover=?,parse_status=?,parse_error=?,updated_at=? WHERE id=?")
            .bind(directory_id).bind(relative).bind(path.file_name().map(|v| v.to_string_lossy().into_owned()).unwrap_or_default()).bind(format.as_str()).bind(&title).bind(&author).bind(size).bind(mtime).bind(&hash).bind(has_cover).bind(status).bind(&parse_error).bind(now).bind(id).execute(&mut *tx).await?;
        sqlx::query("DELETE FROM text_chapters WHERE publication_id=?")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM cbz_pages WHERE publication_id=?")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        id
    };
    if format == BookFormat::Cbz && !pages.is_empty() {
        for (chunk_idx, chunk) in pages.chunks(100).enumerate() {
            let base_idx = chunk_idx * 100;
            let mut builder =
                sqlx::QueryBuilder::new("INSERT INTO cbz_pages (publication_id, idx, path, mime) ");
            builder.push_values(chunk.iter().enumerate(), |mut b, (offset, page)| {
                b.push_bind(publication_id)
                    .push_bind((base_idx + offset) as i64)
                    .push_bind(&page.path)
                    .push_bind(&page.mime);
            });
            builder.build().execute(&mut *tx).await?;
        }
    }
    if format == BookFormat::Txt
        && let Some(index) = text_index
    {
        insert_text_index(&mut tx, publication_id, "auto", index).await?;
    }
    tx.commit().await?;
    if parsed_ok
        && format == BookFormat::Txt
        && let Some(target) = txt_cache_for_stamp
    {
        write_txt_chapter_stamp(&target).await?;
    }
    if incomplete {
        return Err(io::Error::other(parse_error.expect("failed parse has an error")).into());
    }
    Ok(if parsed_ok { None } else { parse_error })
}

pub(crate) fn txt_chapter_stamp(cache: &Path) -> PathBuf {
    cache.with_file_name("chapter-index-version")
}

async fn write_txt_chapter_stamp(cache: &Path) -> Result<(), AppError> {
    let stamp = txt_chapter_stamp(cache);
    tokio::task::spawn_blocking(move || {
        crate::state::write_cache(&stamp, moth_format::txt::CHAPTER_INDEX_VERSION.as_bytes())
    })
    .await
    .map_err(|error| AppError::Io(std::io::Error::other(error)))??;
    Ok(())
}

pub(crate) async fn write_text_cache(
    state: &AppState,
    id: i64,
    content_version: &str,
    path: &Path,
    encoding: &str,
) -> Result<(), AppError> {
    let path = path.to_owned();
    let requested = (encoding != "auto").then(|| encoding.to_owned());
    let target = state.txt_dir(content_version, encoding).join("book.utf8");
    let stamp_target = target.clone();
    let index = tokio::task::spawn_blocking(move || {
        moth_format::txt::write_indexed_cache(&path, requested.as_deref(), &target)
    })
    .await
    .map_err(|error| AppError::Io(std::io::Error::other(error)))?
    .map_err(|error| AppError::Validation(error.to_string()))?;
    let mut tx = state.db.begin().await?;
    sqlx::query("DELETE FROM text_chapters WHERE publication_id=? AND encoding=?")
        .bind(id)
        .bind(encoding)
        .execute(&mut *tx)
        .await?;
    insert_text_index(&mut tx, id, encoding, index).await?;
    tx.commit().await?;
    write_txt_chapter_stamp(&stamp_target).await?;
    Ok(())
}

enum Discovered {
    Directory(PathBuf),
    File(PathBuf),
}

fn discover_files(root: &Path, sender: mpsc::Sender<Discovered>) -> bool {
    if !root.is_dir() {
        return false;
    }
    if sender
        .blocking_send(Discovered::Directory(root.to_path_buf()))
        .is_err()
    {
        return false;
    }
    let mut complete = true;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(_) => {
                complete = false;
                continue;
            }
        };
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(_) => {
                    complete = false;
                    continue;
                }
            };
            let path = entry.path();
            match entry.file_type() {
                Ok(file_type) if file_type.is_dir() => {
                    if sender
                        .blocking_send(Discovered::Directory(path.clone()))
                        .is_err()
                    {
                        return false;
                    }
                    stack.push(path);
                }
                Ok(file_type) if file_type.is_file() && BookFormat::from_path(&path).is_some() => {
                    if sender.blocking_send(Discovered::File(path)).is_err() {
                        return false;
                    }
                }
                Ok(_) => {}
                Err(_) => complete = false,
            }
        }
    }
    complete
}

async fn insert_text_index(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    id: i64,
    encoding: &str,
    index: moth_format::txt::TextIndex,
) -> Result<(), AppError> {
    if index.chapters.is_empty() {
        return Ok(());
    }
    for (chunk_idx, chunk) in index.chapters.chunks(50).enumerate() {
        let base_idx = chunk_idx * 50;
        let mut builder = sqlx::QueryBuilder::new(
            "INSERT INTO text_chapters (publication_id,encoding,idx,title,byte_start,byte_end,character_count) ",
        );
        builder.push_values(chunk.iter().enumerate(), |mut b, (offset, chapter)| {
            b.push_bind(id)
                .push_bind(encoding)
                .push_bind((base_idx + offset) as i64)
                .push_bind(&chapter.title)
                .push_bind(chapter.byte_start)
                .push_bind(chapter.byte_end)
                .push_bind(chapter.character_count);
        });
        builder.push(" ON CONFLICT(publication_id,encoding,idx) DO UPDATE SET title=excluded.title,byte_start=excluded.byte_start,byte_end=excluded.byte_end,character_count=excluded.character_count");
        builder.build().execute(&mut **tx).await?;
    }
    Ok(())
}

struct CoverWriteResult {
    written: bool,
    error: Option<String>,
}

fn append_error(previous: Option<String>, next: String) -> String {
    previous.map_or(next.clone(), |value| format!("{value}; {next}"))
}

// Caller holds the shared image permit before reading the source cover.
fn write_cover(state: &AppState, content_version: &str, bytes: Vec<u8>) -> CoverWriteResult {
    if bytes.len() > COVER_MAX_BYTES {
        return CoverWriteResult {
            written: false,
            error: Some("cover exceeds the 16 MiB scan limit".to_owned()),
        };
    }
    let dir = state.covers_dir();
    if let Err(error) = std::fs::create_dir_all(&dir) {
        return CoverWriteResult {
            written: false,
            error: Some(format!("could not create cover cache: {error}")),
        };
    }
    let target = state.cover_path(content_version);
    if target.exists() {
        return CoverWriteResult {
            written: true,
            error: None,
        };
    }
    let encoded = (|| {
        // Read only the image header first. This lets us reject pathological
        // dimensions and pixel counts before the decoder allocates a frame.
        let header_reader = ImageReader::new(Cursor::new(bytes.as_slice()))
            .with_guessed_format()
            .map_err(|error| format!("invalid cover: {error}"))?;
        let (width, height) = header_reader
            .into_dimensions()
            .map_err(|error| format!("invalid cover dimensions: {error}"))?;
        if width > COVER_MAX_DIMENSION
            || height > COVER_MAX_DIMENSION
            || u64::from(width).saturating_mul(u64::from(height)) > COVER_MAX_PIXELS
        {
            return Err("cover dimensions exceed the scan limit".to_owned());
        }

        let mut limits = Limits::default();
        limits.max_image_width = Some(COVER_MAX_DIMENSION);
        limits.max_image_height = Some(COVER_MAX_DIMENSION);
        limits.max_alloc = Some(COVER_MAX_ALLOC);
        let mut reader = ImageReader::new(Cursor::new(bytes))
            .with_guessed_format()
            .map_err(|error| format!("invalid cover: {error}"))?;
        reader.limits(limits);
        let image = reader
            .decode()
            .map_err(|error| format!("invalid cover: {error}"))?;
        let image = image.thumbnail(COVER_MAX_EDGE, COVER_MAX_EDGE).to_rgb8();
        let mut output = Vec::new();
        JpegEncoder::new_with_quality(&mut output, 84)
            .encode_image(&image)
            .map_err(|error| format!("could not encode cover: {error}"))?;
        Ok::<_, String>(output)
    })();
    let encoded = match encoded {
        Ok(encoded) => encoded,
        Err(error) => {
            return CoverWriteResult {
                written: false,
                error: Some(error),
            };
        }
    };
    if let Err(error) = crate::state::write_cache(&target, &encoded) {
        return CoverWriteResult {
            written: false,
            error: Some(format!("could not write cover cache: {error}")),
        };
    }
    CoverWriteResult {
        written: true,
        error: None,
    }
}

async fn ensure_directory(db: &SqlitePool, relative: &Path) -> Result<i64, AppError> {
    let mut cache = HashMap::new();
    ensure_directory_cached(db, relative, &mut cache).await
}

async fn ensure_directory_cached(
    db: &SqlitePool,
    relative: &Path,
    cache: &mut HashMap<String, i64>,
) -> Result<i64, AppError> {
    let components: Vec<String> = relative
        .components()
        .filter_map(|component| {
            let name = component.as_os_str().to_string_lossy().into_owned();
            (!name.is_empty()).then_some(name)
        })
        .collect();
    let target_key = components.join("/");
    if let Some(&id) = cache.get(&target_key) {
        return Ok(id);
    }

    let now = now_unix();
    let root_id = if let Some(&id) = cache.get("") {
        id
    } else {
        let id: i64 = sqlx::query_scalar(
            "INSERT INTO directories (parent_id,name,relative_path,updated_at)
             VALUES (NULL,'书库','',?)
             ON CONFLICT(relative_path) DO UPDATE SET updated_at=excluded.updated_at
             RETURNING id",
        )
        .bind(now)
        .fetch_one(db)
        .await?;
        cache.insert(String::new(), id);
        id
    };
    if components.is_empty() {
        return Ok(root_id);
    }

    let mut parent_id = root_id;
    let mut current = String::new();
    for name in components {
        if !current.is_empty() {
            current.push('/');
        }
        current.push_str(&name);
        if let Some(&id) = cache.get(&current) {
            parent_id = id;
            continue;
        }
        parent_id = sqlx::query_scalar(
            "INSERT INTO directories (parent_id,name,relative_path,updated_at)
             VALUES (?,?,?,?)
             ON CONFLICT(relative_path) DO UPDATE SET
               name=excluded.name,parent_id=excluded.parent_id,updated_at=excluded.updated_at
             RETURNING id",
        )
        .bind(parent_id)
        .bind(&name)
        .bind(&current)
        .bind(now)
        .fetch_one(db)
        .await?;
        cache.insert(current.clone(), parent_id);
    }
    Ok(parent_id)
}

fn source_matches(
    path: &Path,
    metadata: io::Result<Metadata>,
    matches: impl FnOnce(&Metadata) -> bool,
) -> io::Result<bool> {
    match metadata {
        Ok(metadata) => Ok(matches(&metadata)),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            Ok(false)
        }
        Err(error) => Err(io::Error::new(
            error.kind(),
            format!("{}: {error}", path.display()),
        )),
    }
}

async fn prune_removed(
    state: &AppState,
    metadata: impl Fn(&Path) -> io::Result<Metadata> + Send + Sync + 'static,
) -> Result<(), AppError> {
    let metadata = std::sync::Arc::new(metadata);
    let mut removed_books = Vec::new();
    let mut removed_directories = Vec::new();
    for (query, directories, removed) in [
        (
            "SELECT id,relative_path FROM publications WHERE id>? ORDER BY id LIMIT 256",
            false,
            &mut removed_books,
        ),
        (
            "SELECT id,relative_path FROM directories WHERE relative_path<>'' AND id>? ORDER BY id LIMIT 256",
            true,
            &mut removed_directories,
        ),
    ] {
        let mut last_id = 0_i64;
        loop {
            let batch: Vec<(i64, String)> = sqlx::query_as(query)
                .bind(last_id)
                .fetch_all(&state.read_db)
                .await?;
            let Some((last, _)) = batch.last() else { break };
            last_id = *last;
            let root = state.config.books_dir.clone();
            let metadata = metadata.clone();
            let missing = tokio::task::spawn_blocking(move || {
                let mut missing = Vec::new();
                for (id, relative) in batch {
                    let path = root.join(relative);
                    let exists = source_matches(&path, metadata(&path), |entry| {
                        if directories {
                            entry.is_dir()
                        } else {
                            entry.is_file() && BookFormat::from_path(&path).is_some()
                        }
                    })?;
                    if !exists {
                        missing.push(id);
                    }
                }
                Ok::<_, io::Error>(missing)
            })
            .await
            .map_err(io::Error::other)??;
            removed.extend(missing);
        }
    }

    let mut tx = state.db.begin().await?;
    let root = state.config.books_dir.clone();
    let is_available = tokio::task::spawn_blocking(move || {
        source_matches(&root, metadata(&root), Metadata::is_dir)
    })
    .await
    .map_err(io::Error::other)??;
    if !is_available {
        return Err(io::Error::new(io::ErrorKind::NotFound, "书库根目录不可用").into());
    }
    for id in removed_books {
        sqlx::query("DELETE FROM publications WHERE id=?")
            .bind(id)
            .execute(&mut *tx)
            .await?;
    }
    for id in removed_directories {
        sqlx::query("DELETE FROM directories WHERE id=?")
            .bind(id)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    Ok(())
}

/// Remove orphaned derived cache entries under `MOTH_DATA_DIR` after a complete
/// scan so deleted, modified, or older-adapter books do not grow `/data`
/// without bound.
async fn prune_derived_caches(state: &AppState) -> Result<(), AppError> {
    let rows = sqlx::query("SELECT DISTINCT format, sha256 FROM publications")
        .fetch_all(&state.read_db)
        .await?;
    let mut live_covers = HashSet::with_capacity(rows.len());
    let mut live_cbz_versions = HashSet::new();
    let mut live_dimension_files = HashSet::new();
    let mut live_txt_versions = HashSet::new();
    let mut live_mobi_versions = HashSet::new();

    for row in rows {
        let format: String = row.try_get("format")?;
        let hash: String = row.try_get("sha256")?;
        let base_version = crate::books::content_version(&hash, &format, None);
        live_covers.insert(format!("{base_version}.jpg"));
        match format.as_str() {
            "cbz" => {
                live_dimension_files.insert(format!("{base_version}-v1.json"));
                live_cbz_versions.insert(base_version);
            }
            "txt" => {
                for encoding in crate::books::SUPPORTED_TXT_ENCODINGS {
                    live_txt_versions.insert(crate::books::content_version(
                        &hash,
                        "txt",
                        Some(encoding),
                    ));
                }
            }
            "mobi" => {
                live_mobi_versions.insert(base_version);
            }
            _ => {}
        }
    }

    {
        let mut jobs = state.conversion_jobs.lock().await;
        jobs.retain(|version, status| {
            let keep_preparing = matches!(status, crate::state::ConversionState::Preparing);
            if keep_preparing {
                live_mobi_versions.insert(version.clone());
            }
            keep_preparing || live_mobi_versions.contains(version)
        });
    }
    state.cbz_archives.clear();

    let data_dir = state.config.data_dir.clone();
    tokio::task::spawn_blocking(move || {
        prune_cache_dir(&data_dir.join("covers"), &live_covers, false);
        prune_cache_dir(&data_dir.join("thumbnails"), &live_cbz_versions, true);
        prune_cache_dir(
            &data_dir.join("page-dimensions"),
            &live_dimension_files,
            false,
        );
        prune_cache_dir(&data_dir.join("txt"), &live_txt_versions, true);
        prune_cache_dir(&data_dir.join("mobi"), &live_mobi_versions, true);
    })
    .await
    .map_err(|error| AppError::Io(std::io::Error::other(error)))?;
    Ok(())
}

fn prune_cache_dir(dir: &Path, live_names: &HashSet<String>, dirs_expected: bool) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.ends_with(".tmp") || live_names.contains(&name) {
            continue;
        }
        let path = entry.path();
        let is_dir = entry
            .file_type()
            .map(|kind| kind.is_dir())
            .unwrap_or(dirs_expected);
        let result = if is_dir {
            std::fs::remove_dir_all(&path)
        } else {
            std::fs::remove_file(&path)
        };
        if let Err(error) = result
            && error.kind() != std::io::ErrorKind::NotFound
        {
            tracing::debug!(path = %path.display(), %error, "could not prune stale cache entry");
        }
    }
}

pub(crate) fn normalize_relative(path: &str) -> Result<String, AppError> {
    let path = path.replace('\\', "/");
    let mut parts = Vec::new();
    for component in Path::new(&path).components() {
        match component {
            std::path::Component::Normal(value) => parts.push(value.to_string_lossy().to_string()),
            std::path::Component::CurDir => {}
            _ => {
                return Err(AppError::Validation(
                    "path must stay inside the book root".to_owned(),
                ));
            }
        }
    }
    Ok(parts.join("/"))
}

fn breadcrumbs(path: &str) -> Vec<Breadcrumb> {
    let mut out = vec![Breadcrumb {
        name: "目录".to_owned(),
        path: String::new(),
    }];
    let mut current = String::new();
    for part in path.split('/').filter(|part| !part.is_empty()) {
        current = if current.is_empty() {
            part.to_owned()
        } else {
            format!("{current}/{part}")
        };
        out.push(Breadcrumb {
            name: part.to_owned(),
            path: current.clone(),
        });
    }
    out
}

pub(crate) fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|value| value.as_secs() as i64)
        .unwrap_or(0)
}

pub(crate) fn hash_file(path: &Path) -> Result<String, AppError> {
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    std::io::copy(&mut file, &mut hasher)?;
    Ok(hex::encode(hasher.finalize()))
}

async fn hash_file_async(path: &Path) -> Result<String, AppError> {
    let path = path.to_owned();
    tokio::task::spawn_blocking(move || hash_file(&path))
        .await
        .map_err(|error| AppError::Io(std::io::Error::other(error)))?
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{config::Config, db, state::AppState};
    use std::io::Write;

    async fn test_state() -> (tempfile::TempDir, AppState) {
        let temp = tempfile::tempdir().expect("temporary directory");
        let books = temp.path().join("books");
        let data = temp.path().join("data");
        std::fs::create_dir_all(&books).expect("book root");
        let mut config = Config::for_test(data);
        config.books_dir = books;
        let pool = db::connect(&config).await.expect("database");
        (temp, AppState::new(config, pool))
    }

    async fn publication_rows(state: &AppState) -> Vec<(i64, String, String)> {
        sqlx::query_as("SELECT id,relative_path,sha256 FROM publications ORDER BY relative_path")
            .fetch_all(&state.db)
            .await
            .expect("publication rows")
    }

    async fn scan(state: &AppState) {
        run_scan(state, false).await.expect("scan");
    }

    #[test]
    fn collects_empty_and_nested_directories_without_indexing_unsupported_files() {
        let temp = tempfile::tempdir().expect("temporary directory");
        let nested = temp.path().join("小说").join("空目录");
        std::fs::create_dir_all(&nested).expect("nested directories");
        std::fs::write(temp.path().join("novel.txt"), "第一章\n内容").expect("text fixture");
        std::fs::write(temp.path().join("ignored.pdf"), b"not indexed")
            .expect("unsupported fixture");
        let collected = collect_files(temp.path());
        assert!(collected.complete);
        assert_eq!(collected.files.len(), 1);
        assert!(collected.directories.contains(&nested));
    }

    #[test]
    fn rejects_parent_paths() {
        assert!(normalize_relative("../secret").is_err());
        assert_eq!(normalize_relative("a\\b").unwrap(), "a/b");
    }

    #[tokio::test]
    async fn cleanup_keeps_every_book_when_a_later_directory_cannot_be_verified() {
        let (_temp, state) = test_state().await;
        let shelf = state.config.books_dir.join("shelf");
        std::fs::create_dir(&shelf).unwrap();
        let book = shelf.join("book.txt");
        std::fs::write(&book, "Chapter one\nGreetings").unwrap();
        scan(&state).await;
        let (id, _, _) = publication_rows(&state).await.remove(0);
        sqlx::query("INSERT INTO reading_progress VALUES (?, 'version', '{}', 0.4, 1)")
            .bind(id)
            .execute(&state.db)
            .await
            .unwrap();
        std::fs::remove_file(&book).unwrap();

        let error = prune_removed(&state, move |path| {
            if path == shelf {
                return Err(io::Error::from(io::ErrorKind::PermissionDenied));
            }
            std::fs::metadata(path)
        })
        .await
        .unwrap_err();

        assert!(
            matches!(error, AppError::Io(error) if error.kind() == io::ErrorKind::PermissionDenied)
        );
        assert_eq!(publication_rows(&state).await[0].0, id);
        let progress: f64 =
            sqlx::query_scalar("SELECT progress FROM reading_progress WHERE publication_id=?")
                .bind(id)
                .fetch_one(&state.db)
                .await
                .unwrap();
        assert_eq!(progress, 0.4);
    }

    #[tokio::test]
    async fn manual_scan_retries_failed_publications_with_unchanged_files() {
        let (_temp, state) = test_state().await;
        let book = state.config.books_dir.join("book.txt");
        std::fs::write(&book, "Chapter one\nGreetings").unwrap();
        scan(&state).await;
        let rows = publication_rows(&state).await;
        let id = rows[0].0;
        // Recreate the database state left by a transient parse error.
        sqlx::query("UPDATE publications SET parse_status='error',parse_error='temporary'")
            .execute(&state.db)
            .await
            .unwrap();
        sqlx::query("DELETE FROM text_chapters")
            .execute(&state.db)
            .await
            .unwrap();
        sqlx::query("INSERT INTO reading_progress VALUES (?, 'version', '{}', 0.4, 1)")
            .bind(id)
            .execute(&state.db)
            .await
            .unwrap();
        scan(&state).await;
        let before: String = sqlx::query_scalar("SELECT parse_status FROM publications")
            .fetch_one(&state.db)
            .await
            .unwrap();
        assert_eq!(before, "error");

        std::fs::write(
            state.config.books_dir.join("broken.cbz"),
            b"invalid archive",
        )
        .unwrap();
        run_scan(&state, true).await.unwrap();
        assert!(publication_rows(&state).await.contains(&rows[0]));
        let (status, error): (String, Option<String>) =
            sqlx::query_as("SELECT parse_status,parse_error FROM publications WHERE id=?")
                .bind(id)
                .fetch_one(&state.db)
                .await
                .unwrap();
        assert_eq!((status.as_str(), error), ("ok", None));
        let chapters: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM text_chapters WHERE publication_id=?")
                .bind(id)
                .fetch_one(&state.db)
                .await
                .unwrap();
        assert!(chapters > 0);
        let progress: f64 =
            sqlx::query_scalar("SELECT progress FROM reading_progress WHERE publication_id=?")
                .bind(id)
                .fetch_one(&state.db)
                .await
                .unwrap();
        assert_eq!(progress, 0.4);
        assert_eq!(state.scan_status.lock().await.errors, 1);
    }

    #[tokio::test]
    async fn search_reuses_the_hidden_shelf_snapshot_until_home_refreshes_it() {
        let (_temp, state) = test_state().await;
        let shelf = state.config.books_dir.join("shelf");
        std::fs::create_dir(&shelf).unwrap();
        scan(&state).await;
        let initial = hidden_shelf_snapshot(&state, false).await.unwrap();
        assert!(initial.is_empty());

        let marker = shelf.join("hide");
        std::fs::write(&marker, "").unwrap();
        let cached = hidden_shelf_snapshot(&state, false).await.unwrap();
        assert!(std::sync::Arc::ptr_eq(&initial, &cached));
        let refreshed = hidden_shelf_snapshot(&state, true).await.unwrap();
        assert_eq!(refreshed.as_slice(), &["shelf"]);

        std::fs::remove_file(marker).unwrap();
        let cached = hidden_shelf_snapshot(&state, false).await.unwrap();
        assert!(std::sync::Arc::ptr_eq(&refreshed, &cached));
        assert!(
            hidden_shelf_snapshot(&state, true)
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn scan_indexes_nested_books_and_prunes_deleted_files() {
        let (_temp, state) = test_state().await;
        let nested = state.config.books_dir.join("中文").join("子目录");
        std::fs::create_dir_all(&nested).expect("nested directory");
        std::fs::write(nested.join("story.txt"), "第一章\n正文").expect("TXT");
        std::fs::write(state.config.books_dir.join("ignore.pdf"), b"not supported")
            .expect("unsupported file");

        scan(&state).await;
        let rows = publication_rows(&state).await;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].1, "中文/子目录/story.txt");
        let directory_count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM directories WHERE relative_path <> ''")
                .fetch_one(&state.db)
                .await
                .expect("directory count");
        assert_eq!(directory_count, 2);

        std::fs::remove_file(nested.join("story.txt")).expect("delete TXT");
        scan(&state).await;
        assert!(publication_rows(&state).await.is_empty());
    }

    #[tokio::test]
    async fn damaged_cover_keeps_publication_with_format_placeholder() {
        let (_temp, state) = test_state().await;
        let path = state.config.books_dir.join("damaged.cbz");
        let mut archive = zip::ZipWriter::new(std::fs::File::create(&path).expect("CBZ"));
        archive
            .start_file("001.jpg", zip::write::SimpleFileOptions::default())
            .expect("page entry");
        archive.write_all(b"not an image").expect("page bytes");
        archive.finish().expect("CBZ archive");

        scan(&state).await;
        let row = sqlx::query(
            "SELECT has_cover,parse_status,parse_error FROM publications WHERE relative_path='damaged.cbz'",
        )
        .fetch_one(&state.db)
        .await
        .expect("publication row");
        assert!(!row.try_get::<bool, _>("has_cover").expect("cover flag"));
        assert_eq!(
            row.try_get::<String, _>("parse_status").expect("status"),
            "ok"
        );
        assert!(
            row.try_get::<Option<String>, _>("parse_error")
                .expect("parse error")
                .is_some()
        );
    }

    #[tokio::test]
    async fn oversized_cover_is_rejected_before_decode() {
        let (_temp, state) = test_state().await;
        let mut png = Cursor::new(Vec::new());
        image::DynamicImage::new_rgb8(COVER_MAX_DIMENSION + 1, 1)
            .write_to(&mut png, image::ImageFormat::Png)
            .expect("PNG fixture");

        let result = write_cover(&state, "oversized", png.into_inner());
        assert!(!result.written);
        assert!(
            result
                .error
                .as_deref()
                .is_some_and(|message| message.contains("dimensions"))
        );
        assert!(!state.cover_path("oversized").exists());
    }

    #[tokio::test]
    async fn scan_skips_unchanged_files_and_reindexes_modified_content() {
        let (_temp, state) = test_state().await;
        let path = state.config.books_dir.join("story.txt");
        std::fs::write(&path, "第一章\n旧内容").expect("TXT");
        scan(&state).await;
        let first = publication_rows(&state).await;
        assert_eq!(first.len(), 1);

        scan(&state).await;
        let unchanged = publication_rows(&state).await;
        assert_eq!(unchanged, first);

        std::fs::write(&path, "第一章\n新内容\n更多内容").expect("modified TXT");
        scan(&state).await;
        let modified = publication_rows(&state).await;
        assert_eq!(modified.len(), 1);
        assert_eq!(modified[0].0, first[0].0);
        assert_ne!(modified[0].2, first[0].2);
    }

    #[tokio::test]
    async fn scan_preserves_id_on_unique_move_but_not_for_duplicates() {
        let (_temp, state) = test_state().await;
        let original = state.config.books_dir.join("original.txt");
        std::fs::write(&original, "第一章\n同一份内容").expect("TXT");
        scan(&state).await;
        let first_id = publication_rows(&state).await[0].0;

        let moved = state.config.books_dir.join("nested").join("moved.txt");
        std::fs::create_dir_all(moved.parent().expect("parent")).expect("directory");
        std::fs::rename(&original, &moved).expect("move");
        scan(&state).await;
        let moved_row = publication_rows(&state).await;
        assert_eq!(moved_row.len(), 1);
        assert_eq!(moved_row[0].0, first_id);
        assert_eq!(moved_row[0].1, "nested/moved.txt");

        std::fs::copy(&moved, state.config.books_dir.join("duplicate.txt")).expect("duplicate");
        scan(&state).await;
        let duplicate_rows = publication_rows(&state).await;
        assert_eq!(duplicate_rows.len(), 2);
        assert_ne!(duplicate_rows[0].0, duplicate_rows[1].0);

        // If one of two duplicate files moves, the missing candidate is
        // unambiguous and should retain its own ID while the live duplicate
        // remains untouched.
        let duplicate_id = duplicate_rows
            .iter()
            .find(|row| row.1 == "duplicate.txt")
            .expect("duplicate row")
            .0;
        let duplicate_moved = state
            .config
            .books_dir
            .join("nested")
            .join("duplicate-moved.txt");
        std::fs::rename(
            state.config.books_dir.join("duplicate.txt"),
            &duplicate_moved,
        )
        .expect("move duplicate");
        scan(&state).await;
        let moved_duplicates = publication_rows(&state).await;
        assert!(
            moved_duplicates
                .iter()
                .any(|row| row.0 == duplicate_id && row.1 == "nested/duplicate-moved.txt")
        );
    }

    #[tokio::test]
    async fn incomplete_scan_does_not_prune_existing_index() {
        let (_temp, state) = test_state().await;
        let path = state.config.books_dir.join("story.txt");
        std::fs::write(&path, "第一章\n正文").expect("TXT");
        scan(&state).await;
        assert_eq!(publication_rows(&state).await.len(), 1);

        std::fs::remove_dir_all(&state.config.books_dir).expect("temporarily unavailable root");
        scan(&state).await;
        assert_eq!(publication_rows(&state).await.len(), 1);
    }

    #[tokio::test]
    async fn search_groups_directories_and_books_and_filters_hidden_subtrees() {
        let (_temp, state) = test_state().await;
        let visible_shelf = ensure_directory(&state.db, Path::new("中文书架/系列"))
            .await
            .expect("visible series");
        let hidden_series = ensure_directory(&state.db, Path::new("隐藏书架/系列"))
            .await
            .expect("hidden series");
        std::fs::create_dir_all(state.config.books_dir.join("隐藏书架")).expect("hidden shelf");
        std::fs::write(state.config.books_dir.join("隐藏书架").join("hide"), "")
            .expect("hide marker");
        for (directory_id, title, filename) in [
            (visible_shelf, "中文小说 10", "卷10.txt"),
            (hidden_series, "中文小说 20", "卷20.txt"),
        ] {
            sqlx::query("INSERT INTO publications (directory_id,relative_path,filename,format,title,file_size,mtime_ns,sha256,parse_status,added_at,updated_at) VALUES (?,?,?,?,?,?,?,?,?,?,?)")
                .bind(directory_id)
                .bind(format!("{title}.txt"))
                .bind(filename)
                .bind("txt")
                .bind(title)
                .bind(1_i64)
                .bind(1_i64)
                .bind(filename)
                .bind("ok")
                .bind(1_i64)
                .bind(1_i64)
                .execute(&state.db)
                .await
                .expect("publication");
        }

        let hidden = hidden_shelf_paths(&state.db, &state.config.books_dir)
            .await
            .expect("hidden paths");
        let shelves = search_directories(&state.db, "中文", &hidden, true, 0, 20)
            .await
            .expect("shelf search");
        assert_eq!(shelves.total, 1);
        assert_eq!(shelves.items[0].name, "中文书架");
        let series = search_directories(&state.db, "系列", &hidden, false, 0, 20)
            .await
            .expect("series search");
        assert_eq!(series.total, 1);
        assert_eq!(series.items[0].path, "中文书架/系列");
        let books = search_books(&state.db, "小说", &hidden, 0, 20)
            .await
            .expect("book search");
        assert_eq!(books.total, 1);
        assert_eq!(books.items[0].filename, "卷10.txt");
        let special = search_books(&state.db, "%", &[], 0, 20)
            .await
            .expect("special search");
        assert_eq!(special.total, 0);
    }

    #[tokio::test]
    async fn fts5_search_handles_unicode_authors_pagination_and_cascade_integrity() {
        let (_temp, state) = test_state().await;

        // Verify migration 0003 dropped the redundant index and created the progress index.
        let redundant: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='index' AND name='text_chapters_lookup_idx'",
        )
        .fetch_one(&state.db)
        .await
        .expect("redundant index check");
        assert_eq!(redundant, 0);
        let progress_idx: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='index' AND name='reading_progress_updated_idx'",
        )
        .fetch_one(&state.db)
        .await
        .expect("progress index check");
        assert_eq!(progress_idx, 1);

        let series_id = ensure_directory(&state.db, Path::new("SciFi Shelf/Étoile Series"))
            .await
            .expect("series");
        for (idx, (title, author, filename)) in [
            ("Café Odyssey", Some("Jules Verne"), "cafe-01.epub"),
            ("三体全集", Some("刘慈欣"), "santi-01.epub"),
        ]
        .into_iter()
        .enumerate()
        {
            sqlx::query(
                "INSERT INTO publications (directory_id,relative_path,filename,format,title,author,file_size,mtime_ns,sha256,parse_status,added_at,updated_at)
                 VALUES (?,?,?,?,?,?,?,?,?,?,?,?)",
            )
            .bind(series_id)
            .bind(format!("SciFi Shelf/Étoile Series/{filename}"))
            .bind(filename)
            .bind("epub")
            .bind(title)
            .bind(author)
            .bind(1_i64)
            .bind(1_i64)
            .bind(format!("hash-{idx}"))
            .bind("ok")
            .bind(1_i64)
            .bind(1_i64)
            .execute(&state.db)
            .await
            .expect("insert publication");
        }

        // >= 3-char queries exercise FTS5 trigram matching with Unicode case folding.
        let dir_hits = search_directories(&state.db, "étoile", &[], false, 0, 20)
            .await
            .expect("unicode dir search");
        assert_eq!(dir_hits.total, 1);
        assert_eq!(dir_hits.items[0].name, "Étoile Series");

        let cafe_hits = search_books(&state.db, "CAFÉ", &[], 0, 20)
            .await
            .expect("unicode book search");
        assert_eq!(cafe_hits.total, 1);
        assert_eq!(cafe_hits.items[0].title, "Café Odyssey");

        let author_hits = search_books(&state.db, "刘慈欣", &[], 0, 20)
            .await
            .expect("author search");
        assert_eq!(author_hits.total, 1);
        assert_eq!(author_hits.items[0].title, "三体全集");

        // Pagination past the end still reports accurate total.
        let past_end = search_books(&state.db, "刘慈欣", &[], 10, 20)
            .await
            .expect("past end search");
        assert_eq!(past_end.total, 1);
        assert!(past_end.items.is_empty());
        assert!(!past_end.has_more);

        // Update and cascade-delete keep FTS5 tables consistent.
        sqlx::query("UPDATE publications SET title='三体修订版' WHERE filename='santi-01.epub'")
            .execute(&state.db)
            .await
            .expect("update title");
        assert_eq!(
            search_books(&state.db, "修订版", &[], 0, 20)
                .await
                .unwrap()
                .total,
            1
        );
        assert_eq!(
            search_books(&state.db, "三体全集", &[], 0, 20)
                .await
                .unwrap()
                .total,
            0
        );

        sqlx::query("DELETE FROM directories WHERE relative_path='SciFi Shelf'")
            .execute(&state.db)
            .await
            .expect("cascade delete shelf");
        sqlx::query("INSERT INTO directories_fts(directories_fts) VALUES('integrity-check')")
            .execute(&state.db)
            .await
            .expect("directories_fts integrity");
        sqlx::query("INSERT INTO publications_fts(publications_fts) VALUES('integrity-check')")
            .execute(&state.db)
            .await
            .expect("publications_fts integrity");
    }

    #[tokio::test]
    async fn move_updates_metadata_without_rebuilding_and_scan_prunes_stale_caches() {
        let (_temp, state) = test_state().await;
        let original = state.config.books_dir.join("old-name.txt");
        std::fs::write(&original, "第一章 序\n正文内容").expect("TXT");
        scan(&state).await;
        let (id, _, hash) = publication_rows(&state).await.remove(0);

        // Verify the TXT cache exists and record a custom marker on an unrelated
        // orphan cache across every cache directory.
        let live_txt_dir = state.txt_dir(
            &crate::books::content_version(&hash, "txt", Some("auto")),
            "auto",
        );
        assert!(live_txt_dir.join("book.utf8").is_file());

        let stale_cover = state.cover_path("stale-cover-v1");
        let stale_thumb = state.thumbnail_path("stale-cbz-v1", 0);
        let stale_dim = state.page_dimensions_path("stale-cbz-v1");
        let stale_txt = state.txt_dir("stale-txt-v1", "auto").join("book.utf8");
        let stale_mobi = state.mobi_dir("stale-mobi-v1").join("book.epub");
        let active_mobi = state.mobi_dir("preparing-mobi-v1").join("book.epub");
        for path in [
            &stale_cover,
            &stale_thumb,
            &stale_dim,
            &stale_txt,
            &stale_mobi,
            &active_mobi,
        ] {
            crate::state::write_cache(path, b"cache").expect("seed cache");
        }
        {
            let mut jobs = state.conversion_jobs.lock().await;
            jobs.insert(
                "stale-mobi-v1".to_owned(),
                crate::state::ConversionState::Ready,
            );
            jobs.insert(
                "preparing-mobi-v1".to_owned(),
                crate::state::ConversionState::Preparing,
            );
        }

        // Move and rename the TXT file; fast path must preserve ID, update title,
        // keep text_chapters intact, and prune stale caches (but not in-flight MOBI).
        let moved = state.config.books_dir.join("系列").join("new-name.txt");
        std::fs::create_dir_all(moved.parent().unwrap()).expect("series dir");
        std::fs::rename(&original, &moved).expect("rename");
        scan(&state).await;

        let row = sqlx::query("SELECT id, title, relative_path FROM publications")
            .fetch_one(&state.read_db)
            .await
            .expect("moved publication");
        assert_eq!(row.try_get::<i64, _>("id").unwrap(), id);
        assert_eq!(row.try_get::<String, _>("title").unwrap(), "new-name");
        assert_eq!(
            row.try_get::<String, _>("relative_path").unwrap(),
            "系列/new-name.txt"
        );
        let chapters: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM text_chapters WHERE publication_id=?")
                .bind(id)
                .fetch_one(&state.read_db)
                .await
                .expect("chapter count");
        assert_eq!(chapters, 1);

        assert!(live_txt_dir.join("book.utf8").is_file());
        assert!(!stale_cover.exists());
        assert!(!stale_thumb.parent().unwrap().exists());
        assert!(!stale_dim.exists());
        assert!(!stale_txt.parent().unwrap().parent().unwrap().exists());
        assert!(!stale_mobi.parent().unwrap().parent().unwrap().exists());
        assert!(active_mobi.is_file());

        let jobs = state.conversion_jobs.lock().await;
        assert!(!jobs.contains_key("stale-mobi-v1"));
        assert!(jobs.contains_key("preparing-mobi-v1"));
    }
}
