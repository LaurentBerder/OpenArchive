use anyhow::{Context, Result};
use chrono::{DateTime, Local, NaiveDate, Utc};
use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, Cursor, ErrorKind, Seek, Write};
use std::path::{Path, PathBuf};
use std::time::SystemTime;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex, mpsc};
use zip::write::{FileOptions, SimpleFileOptions};
use zip::{AesMode, CompressionMethod, ZipArchive, ZipWriter};

use crate::core::io as file_io;
use crate::core::filter::{self, EntryFilter};
use crate::core::inputs::{self, Input};
use crate::core::paths;
use crate::core::{ArchiveEntry, ArchiveReader, ArchiveWriter, CompressionOptions, ExtractOptions, Progress};

/// Target uncompressed size of one parallel ZIP batch. The compressed batch is
/// held in memory until it is merged, so this value directly bounds per-worker
/// memory.
const DEFAULT_BATCH_BYTES: u64 = 32 * 1024 * 1024;

/// Cap the number of entries in one batch so many tiny files still produce
/// reasonably sized work units without huge local-file tables.
const MAX_BATCH_FILES: usize = 256;

/// Total budget for prepared (not yet merged) batches. Batch size is derived
/// from this budget and the requested thread count.
const MAX_INFLIGHT_BYTES: u64 = 256 * 1024 * 1024;

#[derive(Debug, Clone)]
struct ZipItem {
    path: PathBuf,
    name: String,
    size: u64,
    /// The file's modification time, if zip can store it.
    modified: Option<zip::DateTime>,
}

/// A file's modification time as a zip (MS-DOS) timestamp: local time, as
/// zip stores no time zone (7-Zip and Windows do the same). `None` when
/// unknown or outside the format's 1980–2107 range; the entry then gets the
/// time the archive is written.
fn zip_time(metadata: &fs::Metadata) -> Option<zip::DateTime> {
    use chrono::{Datelike, Timelike};

    let local = chrono::DateTime::<chrono::Local>::from(metadata.modified().ok()?);
    zip::DateTime::from_date_and_time(
        u16::try_from(local.year()).ok()?,
        local.month() as u8,
        local.day() as u8,
        local.hour() as u8,
        local.minute() as u8,
        local.second() as u8,
    )
    .ok()
}

/// `options` with the entry's own modification time, when known.
fn dated<'k>(options: FileOptions<'k, ()>, modified: Option<zip::DateTime>) -> FileOptions<'k, ()> {
    match modified {
        Some(time) => options.last_modified_time(time),
        None => options,
    }
}

/// A prepared batch that was larger than the in-memory batch budget and was
/// spilled to a temporary sub-archive.
struct TempBatch {
    path: PathBuf,
}

impl Drop for TempBatch {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

enum PreparedBatch {
    Memory(Cursor<Vec<u8>>),
    Temp(TempBatch),
}

static TEMP_BATCH_COUNTER: AtomicU64 = AtomicU64::new(0);

fn create_temp_batch_file() -> io::Result<(PathBuf, File)> {
    for _ in 0..64 {
        let path = std::env::temp_dir().join(format!(
            "openarchive-zip-{}-{}.tmp",
            std::process::id(),
            TEMP_BATCH_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));

        match OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(file) => return Ok((path, file)),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }

    Err(io::Error::new(
        ErrorKind::AlreadyExists,
        "could not allocate a unique temporary ZIP batch file",
    ))
}

fn zip_batch_limit(num_threads: usize) -> u64 {
    let requested = std::env::var("OPENARCHIVE_ZIP_BATCH_BYTES")
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
        .unwrap_or(DEFAULT_BATCH_BYTES)
        .max(1);

    // Split the in-flight budget across the requested workers instead of
    // silently capping worker count. With the default 256 MB / 32 MB this is
    // 8 workers; with 12 threads each batch is ~21 MB and all 12 workers run.
    let per_worker = (MAX_INFLIGHT_BYTES / num_threads.max(1) as u64).max(1);

    // `per_worker` is at least 1, so the bounds are ordered.
    requested.clamp(1, per_worker.min(MAX_INFLIGHT_BYTES))
}

fn batch_bytes(batch: &[ZipItem]) -> u64 {
    batch
        .iter()
        .fold(0u64, |acc, item| acc.saturating_add(item.size))
}

/// Group files by uncompressed size and entry count. Entry order is preserved.
/// A single oversized file forms a block of its own; callers that need strict
/// memory bounds stream such files instead of preparing them.
fn build_batches(items: Vec<ZipItem>, max_batch_bytes: u64) -> Vec<Vec<ZipItem>> {
    let mut batches: Vec<Vec<ZipItem>> = Vec::new();
    let mut current: Vec<ZipItem> = Vec::new();
    let mut current_bytes = 0u64;

    for item in items {
        let would_exceed_bytes = current_bytes.saturating_add(item.size) > max_batch_bytes;
        let would_exceed_count = current.len() >= MAX_BATCH_FILES;

        if !current.is_empty() && (would_exceed_bytes || would_exceed_count) {
            batches.push(std::mem::take(&mut current));
            current_bytes = 0;
        }

        current_bytes = current_bytes.saturating_add(item.size);
        current.push(item);
    }

    if !current.is_empty() {
        batches.push(current);
    }

    batches
}

pub struct ZipHandler {
    path: PathBuf,
    password: Option<String>,
}

impl ZipHandler {
    pub fn new<P: AsRef<Path>>(path: P, password: Option<String>) -> Self {
        Self {
            path: path.as_ref().to_path_buf(),
            password,
        }
    }
}

/// A zip (MS-DOS) timestamp as a UTC date. It carries no time zone; like
/// 7-Zip and Windows, it is read as local time. `None` when invalid.
fn dos_time_to_utc(time: zip::DateTime) -> Option<DateTime<Utc>> {
    let naive = NaiveDate::from_ymd_opt(time.year().into(), time.month().into(), time.day().into())?
        .and_hms_opt(time.hour().into(), time.minute().into(), time.second().into())?;
    // `earliest` picks a time in a DST overlap; a time in a DST gap does not exist.
    Some(naive.and_local_timezone(Local).earliest()?.with_timezone(&Utc))
}

impl ArchiveReader for ZipHandler {
    fn list(&mut self) -> Result<Vec<ArchiveEntry>> {
        let file = File::open(&self.path)
            .with_context(|| format!("Failed to open zip archive: {}", self.path.display()))?;
        let mut archive = ZipArchive::new(file)?;

        let mut entries = Vec::new();
        for i in 0..archive.len() {
            let file = archive.by_index_raw(i)?;
            entries.push(ArchiveEntry {
                name: file.name().to_string(),
                size: file.size(),
                compressed_size: Some(file.compressed_size()),
                is_dir: file.is_dir(),
                modified: file.last_modified().and_then(dos_time_to_utc),
                crc32: Some(file.crc32() as u64),
                encrypted: file.encrypted(),
            });
        }

        Ok(entries)
    }

    fn extract(&mut self, options: &ExtractOptions, filter: Option<&EntryFilter>) -> Result<()> {
        let file = File::open(&self.path)
            .with_context(|| format!("Failed to open zip archive: {}", self.path.display()))?;
        let mut archive = ZipArchive::new(file)?;

        // 1. Collect directories and filtered file entries
        let mut dirs_to_create: HashSet<PathBuf> = HashSet::new();
        dirs_to_create.insert(options.output_dir.clone());
        let mut files_to_extract: Vec<(usize, PathBuf, u64, Option<SystemTime>)> = Vec::new();
        let mut dir_dates = file_io::DirDates::default();

        for i in 0..archive.len() {
            // Metadata only: `by_index` would also build a decompressor
            // (and its buffers) for every entry just to read its name.
            let file = archive.by_index_raw(i)?;
            let name = file.name();

            if !filter::selected(filter, name) {
                continue;
            }

            let Some(target_path) = paths::entry_target(&options.output_dir, name, options.flat)?
            else {
                continue;
            };

            let modified = file.last_modified().and_then(dos_time_to_utc).map(SystemTime::from);
            if file.is_dir() {
                if !options.flat {
                    dir_dates.push(target_path.clone(), modified);
                    dirs_to_create.insert(target_path);
                }
            } else {
                // Existing file: overwrite, skip, rename or ask (OA-9).
                let Some(target_path) = options.conflicts.resolve(&target_path)? else {
                    continue;
                };
                if let Some(parent) = target_path.parent() {
                    // Most files share a parent; only allocate a new key once.
                    if !dirs_to_create.contains(parent) {
                        dirs_to_create.insert(parent.to_path_buf());
                    }
                }
                files_to_extract.push((i, target_path, file.size(), modified));
            }
        }

        if let Some(progress) = &options.progress {
            let total = files_to_extract.iter().fold(0u64, |acc, (_, _, size, _)| acc.saturating_add(*size));
            progress.set_total(total);
        }

        // 2. Pre-create all directories up front sequentially
        for dir in &dirs_to_create {
            fs::create_dir_all(dir)?;
        }

        if files_to_extract.is_empty() {
            dir_dates.apply();
            return Ok(());
        }

        // 3. Determine parallelism
        let num_threads = options.thread_count();

        let pass = options.password.as_deref().or(self.password.as_deref());

        if num_threads <= 1 || files_to_extract.len() <= 1 {
            // Sequential path
            for (i, target_path, size, modified) in files_to_extract {
                let mut file = if let Some(p) = pass {
                    archive.by_index_decrypt(i, p.as_bytes())?
                } else {
                    archive.by_index(i)?
                };
                file_io::copy_to_file(&mut file, &target_path, size, modified, options.progress.as_deref())?;
            }
        } else {
            // Parallel extraction: each worker thread has an independent archive handle
            let worker_count = num_threads.min(files_to_extract.len());
            let next_idx = AtomicUsize::new(0);
            let first_err: Mutex<Option<anyhow::Error>> = Mutex::new(None);
            let pass = pass.map(|s| s.to_string());
            let archive_path = &self.path;
            let files_ref = &files_to_extract;

            std::thread::scope(|s| {
                for _ in 0..worker_count {
                    s.spawn(|| {
                        let f = match File::open(archive_path) {
                            Ok(f) => f,
                            Err(e) => {
                                let mut g = first_err.lock().unwrap();
                                if g.is_none() {
                                    *g = Some(e.into());
                                }
                                return;
                            }
                        };
                        let mut arch = match ZipArchive::new(f) {
                            Ok(a) => a,
                            Err(e) => {
                                let mut g = first_err.lock().unwrap();
                                if g.is_none() {
                                    *g = Some(e.into());
                                }
                                return;
                            }
                        };

                        loop {
                            if first_err.lock().unwrap().is_some() {
                                break;
                            }
                            let idx = next_idx.fetch_add(1, Ordering::Relaxed);
                            if idx >= files_ref.len() {
                                break;
                            }
                            let (entry_idx, ref target_path, size, modified) = files_ref[idx];
                            let res: Result<()> = (|| {
                                let mut file = if let Some(ref p) = pass {
                                    arch.by_index_decrypt(entry_idx, p.as_bytes())?
                                } else {
                                    arch.by_index(entry_idx)?
                                };
                                file_io::copy_to_file(&mut file, target_path, size, modified, options.progress.as_deref())?;
                                Ok(())
                            })();

                            if let Err(e) = res {
                                let mut g = first_err.lock().unwrap();
                                if g.is_none() {
                                    *g = Some(e);
                                }
                                break;
                            }
                        }
                    });
                }
            });

            if let Some(err) = first_err.into_inner().unwrap() {
                return Err(err);
            }
        }

        dir_dates.apply();
        Ok(())
    }

    fn test(&mut self, password: Option<&str>, filter: Option<&EntryFilter>, progress: Option<&Progress>) -> Result<()> {
        let file = File::open(&self.path)
            .with_context(|| format!("Failed to open zip archive: {}", self.path.display()))?;
        let mut archive = ZipArchive::new(file)?;

        let pass = password.or(self.password.as_deref());

        if let Some(progress) = progress {
            let mut total = 0u64;
            for i in 0..archive.len() {
                let file = archive.by_index_raw(i)?;
                if filter::selected(filter, file.name()) {
                    total = total.saturating_add(file.size());
                }
            }
            progress.set_total(total);
        }
        for i in 0..archive.len() {
            if !filter::selected(filter, archive.by_index_raw(i)?.name()) {
                continue;
            }
            let mut file = if let Some(p) = pass {
                archive.by_index_decrypt(i, p.as_bytes())?
            } else {
                archive.by_index(i)?
            };
            file_io::drain(&mut file, progress)?;
        }

        Ok(())
    }
}

fn write_zip_batch<W: Write + Seek>(
    writer: &mut ZipWriter<W>,
    batch: &[ZipItem],
    file_options: FileOptions<'_, ()>,
) -> Result<()> {
    for item in batch {
        writer.start_file(item.name.clone(), dated(file_options, item.modified))?;
        file_io::copy_file_to(&item.path, item.size, writer)?;
    }
    Ok(())
}

/// Compress ZIP batches on a worker pool and merge them in archive order.
///
/// Each worker prepares a complete sub-archive. Batches larger than the
/// in-memory batch budget are written to temporary files instead of `Vec`s, so
/// large files can still be compressed in parallel without unbounded RAM. A
/// sliding window prevents workers from running more than `worker_count`
/// batches ahead of the merger.
fn push_parallel_batches<W: Write + Seek>(
    writer: &mut ZipWriter<W>,
    batches: Vec<Vec<ZipItem>>,
    file_options: FileOptions<'_, ()>,
    worker_count: usize,
    spill_threshold: u64,
) -> Result<()> {
    let worker_count = worker_count.min(batches.len()).max(1);
    let next_idx = AtomicUsize::new(0);
    let failed = AtomicBool::new(false);
    let pushed_gate = Mutex::new(0usize);
    let pushed_cv = Condvar::new();
    let (tx, rx) = mpsc::sync_channel::<(usize, Result<PreparedBatch>)>(worker_count);

    let cancel = || {
        failed.store(true, Ordering::Relaxed);
        // Hold the lock so a waiting worker cannot miss the notification.
        let _guard = pushed_gate.lock().unwrap();
        pushed_cv.notify_all();
    };

    let result: Result<()> = std::thread::scope(|scope| {
        for _ in 0..worker_count {
            let tx = tx.clone();
            let batches = &batches;
            let next_idx = &next_idx;
            let failed = &failed;
            let pushed_gate = &pushed_gate;
            let pushed_cv = &pushed_cv;

            scope.spawn(move || {
                loop {
                    if failed.load(Ordering::Relaxed) {
                        return;
                    }

                    let idx = next_idx.fetch_add(1, Ordering::Relaxed);
                    if idx >= batches.len() {
                        return;
                    }

                    // Window: at most `worker_count` batches may be prepared
                    // ahead of the batch the merger needs next.
                    {
                        let mut pushed = pushed_gate.lock().unwrap();
                        while idx >= *pushed + worker_count {
                            if failed.load(Ordering::Relaxed) {
                                return;
                            }
                            pushed = pushed_cv.wait(pushed).unwrap();
                        }
                    }

                    let batch = &batches[idx];
                    let res: Result<PreparedBatch> = (|| {
                        if batch_bytes(batch) > spill_threshold {
                            let (path, file) = create_temp_batch_file()?;
                            let temp = TempBatch { path };
                            let mut sub_writer = ZipWriter::new(file);
                            write_zip_batch(&mut sub_writer, batch, file_options)?;
                            let file = sub_writer.finish()?;
                            drop(file);
                            Ok(PreparedBatch::Temp(temp))
                        } else {
                            // Do not reserve the whole uncompressed size up
                            // front: compressible data needs far less, and the
                            // Vec will grow as needed.
                            let initial_capacity =
                                (batch_bytes(batch) as usize).min(4 * 1024 * 1024);
                            let cursor = Cursor::new(Vec::with_capacity(initial_capacity));
                            let mut sub_writer = ZipWriter::new(cursor);
                            write_zip_batch(&mut sub_writer, batch, file_options)?;
                            Ok(PreparedBatch::Memory(sub_writer.finish()?))
                        }
                    })();

                    if tx.send((idx, res)).is_err() {
                        return;
                    }
                }
            });
        }

        drop(tx);

        let mut pending: BTreeMap<usize, PreparedBatch> = BTreeMap::new();
        let mut pushed = 0usize;

        while pushed < batches.len() {
            match rx.recv() {
                Ok((idx, Ok(batch))) => {
                    pending.insert(idx, batch);
                }
                Ok((_idx, Err(e))) => {
                    cancel();
                    return Err(e);
                }
                Err(_) => {
                    cancel();
                    anyhow::bail!(
                        "Parallel ZIP compression stopped after {} of {} batches",
                        pushed,
                        batches.len()
                    );
                }
            }

            while let Some(batch) = pending.remove(&pushed) {
                let merged: Result<()> = (|| {
                    match batch {
                        PreparedBatch::Memory(cursor) => {
                            let sub_archive = ZipArchive::new(cursor)?;
                            writer.merge_archive(sub_archive)?;
                        }
                        PreparedBatch::Temp(temp) => {
                            let file = File::open(&temp.path)?;
                            let sub_archive = ZipArchive::new(file)?;
                            writer.merge_archive(sub_archive)?;
                            drop(temp);
                        }
                    }
                    Ok(())
                })();
                if let Err(e) = merged {
                    cancel();
                    return Err(e);
                }

                pushed += 1;
                {
                    let mut gate = pushed_gate.lock().unwrap();
                    *gate = pushed;
                }
                pushed_cv.notify_all();
            }
        }

        Ok(())
    });

    result
}

impl ArchiveWriter for ZipHandler {
    fn create(archive_path: &Path, files: &[Input], options: &CompressionOptions) -> Result<()> {
        let file = File::create(archive_path)
            .with_context(|| format!("Failed to create zip file: {}", archive_path.display()))?;
        let buffered = BufWriter::with_capacity(file_io::ARCHIVE_BUFFER_SIZE, file);
        let mut writer = ZipWriter::new(buffered);

        let (method, comp_level) = if options.level == 0 {
            (CompressionMethod::Stored, None)
        } else {
            (CompressionMethod::Deflated, Some(options.level as i64))
        };

        let base_options = SimpleFileOptions::default()
            .compression_method(method)
            .compression_level(comp_level);

        // Every file entry is AES-256 encrypted when a password is given, as
        // 7-Zip does with `-p` for zip. Directory entries carry no data and
        // stay unencrypted. An empty password means no encryption, matching
        // the 7z writer.
        let file_options: FileOptions<'_, ()> =
            match options.password.as_deref().filter(|p| !p.is_empty()) {
                Some(password) => base_options.with_aes_encryption(AesMode::Aes256, password),
                None => base_options,
            };

        let dir_options =
            SimpleFileOptions::default().compression_method(CompressionMethod::Stored);

        let mut dir_entries: Vec<(String, Option<zip::DateTime>)> = Vec::new();
        let mut file_items: Vec<ZipItem> = Vec::new();

        for source in inputs::sources(files)? {
            if source.is_dir {
                dir_entries.push((format!("{}/", source.name), zip_time(&source.metadata)));
            } else {
                let modified = zip_time(&source.metadata);
                file_items.push(ZipItem { path: source.path, name: source.name, size: source.metadata.len(), modified });
            }
        }

        // Add all directory entries first
        for (dir_name, modified) in dir_entries {
            writer.add_directory(dir_name, dated(dir_options, modified))?;
        }

        if file_items.is_empty() {
            let mut output = writer.finish()?;
            output.flush()?;
            return Ok(());
        }

        let num_threads = options.thread_count();

        let total_size = file_items
            .iter()
            .fold(0u64, |acc, item| acc.saturating_add(item.size));
        let max_batch_bytes = zip_batch_limit(num_threads);
        let use_parallel = num_threads > 1 && file_items.len() > 1 && total_size > max_batch_bytes;

        if !use_parallel {
            // Sequential streaming path for small archives and single-file
            // archives.
            for item in file_items {
                writer.start_file(item.name, dated(file_options, item.modified))?;
                file_io::copy_file_to(&item.path, item.size, &mut writer)?;
            }
        } else {
            // Parallel bounded producer-consumer pipeline. Oversized batches
            // spill to temporary files instead of forcing a sequential run.
            let batches = build_batches(file_items, max_batch_bytes);
            let max_workers_by_memory = (MAX_INFLIGHT_BYTES / max_batch_bytes).max(1) as usize;
            let worker_count = num_threads
                .min(batches.len())
                .min(max_workers_by_memory)
                .max(1);
            push_parallel_batches(
                &mut writer,
                batches,
                file_options,
                worker_count,
                max_batch_bytes,
            )?;
        }

        let mut output = writer.finish()?;
        output.flush()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zip_dates_are_read_as_local_time() {
        let path = std::env::temp_dir().join(format!("openarchive-zipdate-{}.zip", std::process::id()));
        let time = zip::DateTime::from_date_and_time(2021, 3, 4, 5, 6, 8).unwrap();
        let mut writer = ZipWriter::new(File::create(&path).unwrap());
        writer.start_file("a.txt", SimpleFileOptions::default().last_modified_time(time)).unwrap();
        writer.write_all(b"a").unwrap();
        writer.finish().unwrap();

        let entries = ZipHandler::new(&path, None).list().unwrap();
        let local = entries[0].modified.expect("date read").with_timezone(&Local).naive_local();
        assert_eq!(local.to_string(), "2021-03-04 05:06:08");
        let _ = fs::remove_file(&path);
    }

    fn item(size: u64) -> ZipItem {
        ZipItem {
            path: PathBuf::new(),
            name: String::new(),
            size,
            modified: None,
        }
    }

    #[test]
    fn batches_respect_byte_budget() {
        let batches = build_batches(vec![item(4), item(4), item(4), item(4), item(4)], 10);
        assert_eq!(batches.len(), 3);
        assert!(batches.iter().all(|batch| batch_bytes(batch) <= 10));
    }

    #[test]
    fn oversized_item_gets_its_own_batch() {
        let batches = build_batches(vec![item(5), item(20), item(5)], 10);
        assert_eq!(batches.len(), 3);
        assert_eq!(batch_bytes(&batches[1]), 20);
    }

    #[test]
    fn batches_respect_file_count() {
        let batches = build_batches(vec![item(1); MAX_BATCH_FILES + 5], u64::MAX);
        assert_eq!(batches.len(), 2);
        assert!(batches.iter().all(|batch| batch.len() <= MAX_BATCH_FILES));
    }

    #[test]
    fn zero_sized_files_are_batched() {
        let batches = build_batches(vec![item(0); 10], 1024);
        assert_eq!(batches.len(), 1);
        assert_eq!(batches[0].len(), 10);
    }

    #[test]
    fn temp_batch_drop_removes_file() {
        let (path, file) = create_temp_batch_file().unwrap();
        drop(file);
        assert!(path.exists());

        let temp = TempBatch { path: path.clone() };
        drop(temp);
        assert!(!path.exists());
    }
}
