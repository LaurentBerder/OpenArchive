use anyhow::{Context, Result};
use bzip2::Compression as BzCompression;
use chrono::DateTime;
use bzip2::read::MultiBzDecoder;
use bzip2::write::BzEncoder;
use flate2::Compression as GzCompression;
use flate2::read::MultiGzDecoder;
use lzma_rust2::{DICT_SIZE_MAX, DICT_SIZE_MIN, XzOptions, XzReader, XzWriter, XzWriterMt};
use flate2::write::GzEncoder;
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write, empty};
use std::num::NonZeroU64;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use std::sync::atomic::{AtomicUsize, Ordering};
use tar::{EntryType, Header};

use super::stream_compress::{self, Codec, ParallelCompressor};
use crate::core::io as file_io;
use crate::core::filter::{self, EntryFilter};
use crate::core::inputs::{self, Input};
use crate::core::paths;
use crate::core::{
    ArchiveEntry, ArchiveFormat, ArchiveReader, ArchiveWriter, CompressionOptions, ExtractOptions, Progress,
};

struct TarIndexItem {
    offset: u64,
    size: u64,
    target: PathBuf,
    modified: Option<SystemTime>,
}

/// An entry's modification time from its header, if valid.
fn header_time(header: &Header) -> Option<SystemTime> {
    header.mtime().ok().and_then(|secs| UNIX_EPOCH.checked_add(Duration::from_secs(secs)))
}

/// Concurrent writes of large files tend to be slower on Windows with
/// real-time antivirus scanning; large writes are serialized instead.
const LARGE_TAR_ENTRY_BYTES: u64 = 1024 * 1024;

pub struct TarHandler {
    path: PathBuf,
    format: ArchiveFormat,
}

impl TarHandler {
    pub fn new<P: AsRef<Path>>(path: P, format: ArchiveFormat) -> Self {
        Self {
            path: path.as_ref().to_path_buf(),
            format,
        }
    }

    fn open_reader(&self) -> Result<Box<dyn Read + Send>> {
        let file = file_io::open_sequential(&self.path)
            .with_context(|| format!("Failed to open archive: {}", self.path.display()))?;
        let buf_file = BufReader::with_capacity(file_io::ARCHIVE_BUFFER_SIZE, file);
        match self.format {
            ArchiveFormat::Tar => Ok(Box::new(buf_file)),
            ArchiveFormat::TarGz => Ok(Box::new(MultiGzDecoder::new(buf_file))),
            ArchiveFormat::TarBz2 => Ok(Box::new(MultiBzDecoder::new(buf_file))),
            // `true`: like gzip/bzip2 above, read concatenated streams.
            ArchiveFormat::TarXz => Ok(Box::new(XzReader::new(buf_file, true))),
            _ => anyhow::bail!("Unsupported tar format variant"),
        }
    }

    /// Extract a plain (uncompressed, seekable) TAR by indexing entry offsets
    /// first and then copying each entry from an independent file handle.
    /// Returns false when the archive contains something the parallel path does
    /// not preserve (links, special entries, duplicate names), so the caller can
    /// fall back to sequential extraction.
    fn try_extract_plain_parallel(
        &self,
        options: &ExtractOptions,
        filter: Option<&EntryFilter>,
        num_threads: usize,
    ) -> Result<bool> {
        if self.format != ArchiveFormat::Tar || options.flat {
            return Ok(false);
        }

        let file = File::open(&self.path)
            .with_context(|| format!("Failed to open archive: {}", self.path.display()))?;
        let mut archive = tar::Archive::new(file);

        let mut dirs: HashSet<PathBuf> = HashSet::new();
        dirs.insert(options.output_dir.clone());
        let mut dir_dates = file_io::DirDates::default();
        let mut files: Vec<TarIndexItem> = Vec::new();
        let mut targets: HashSet<PathBuf> = HashSet::new();

        for entry in archive.entries_with_seek()? {
            let entry = entry?;
            let entry_type = entry.header().entry_type();
            // Metadata records (e.g. git's `pax_global_header`) are not files
            // and need not force the sequential path.
            if matches!(
                entry_type,
                EntryType::XGlobalHeader | EntryType::XHeader | EntryType::GNULongName | EntryType::GNULongLink
            ) {
                continue;
            }
            let name = entry.path()?.to_string_lossy().to_string();

            if !filter::selected(filter, &name) {
                continue;
            }

            let Some(target_path) = paths::entry_target(&options.output_dir, &name, false)? else {
                continue;
            };

            if entry_type.is_dir() {
                dir_dates.push(target_path.clone(), header_time(entry.header()));
                dirs.insert(target_path);
            } else if entry_type.is_file() {
                if !targets.insert(target_path.clone()) {
                    return Ok(false);
                }
                // Existing file: overwrite, skip, rename or ask (OA-9). If this
                // path falls back to sequential extraction, the answer is
                // remembered and not asked again.
                let Some(target_path) = options.conflicts.resolve(&target_path)? else {
                    continue;
                };
                if let Some(parent) = target_path.parent() {
                    if !dirs.contains(parent) {
                        dirs.insert(parent.to_path_buf());
                    }
                }
                files.push(TarIndexItem {
                    offset: entry.raw_file_position(),
                    size: entry.size(),
                    target: target_path,
                    modified: header_time(entry.header()),
                });
            } else {
                return Ok(false);
            }
        }

        if files.is_empty() {
            for dir in &dirs {
                fs::create_dir_all(dir)?;
            }
            dir_dates.apply();
            return Ok(true);
        }

        let total_size = files
            .iter()
            .fold(0u64, |acc, item| acc.saturating_add(item.size));
        let average_size = total_size / files.len() as u64;
        // Only the indexed (parallel) path knows the total up front; streamed
        // TAR reports bytes without a percentage.
        if let Some(progress) = &options.progress {
            progress.set_total(total_size);
        }

        for dir in &dirs {
            fs::create_dir_all(dir)?;
        }

        if average_size >= LARGE_TAR_ENTRY_BYTES {
            // Large concurrent writes hurt more than the parallelism helps on
            // Windows/AV. Reuse the already-open handle and copy sequentially
            // instead of reopening and rescanning the archive.
            let mut source = archive.into_inner();
            for item in &files {
                source.seek(SeekFrom::Start(item.offset))?;
                let mut reader = Read::by_ref(&mut source).take(item.size);
                file_io::copy_to_file(&mut reader, &item.target, item.size, item.modified, options.progress.as_deref())?;
            }
            dir_dates.apply();
            return Ok(true);
        }

        drop(archive);

        let worker_count = num_threads.min(files.len()).max(1);
        let next_index = AtomicUsize::new(0);
        let first_err: Mutex<Option<anyhow::Error>> = Mutex::new(None);
        let large_write_lock = Mutex::new(());
        let archive_path = &self.path;
        let files_ref = &files;

        std::thread::scope(|scope| {
            for _ in 0..worker_count {
                scope.spawn(|| {
                    let mut source = match File::open(archive_path) {
                        Ok(file) => file,
                        Err(e) => {
                            let mut guard = first_err.lock().unwrap();
                            if guard.is_none() {
                                *guard = Some(e.into());
                            }
                            return;
                        }
                    };

                    loop {
                        if first_err.lock().unwrap().is_some() {
                            break;
                        }

                        let index = next_index.fetch_add(1, Ordering::Relaxed);
                        if index >= files_ref.len() {
                            break;
                        }

                        let item = &files_ref[index];
                        let result: Result<()> = (|| {
                            source.seek(SeekFrom::Start(item.offset))?;
                            // Serialize large writes; small files still run
                            // concurrently across workers.
                            let _large_guard = if item.size >= LARGE_TAR_ENTRY_BYTES {
                                Some(large_write_lock.lock().unwrap())
                            } else {
                                None
                            };
                            let mut reader = Read::by_ref(&mut source).take(item.size);
                            file_io::copy_to_file(&mut reader, &item.target, item.size, item.modified, options.progress.as_deref())?;
                            Ok(())
                        })();

                        if let Err(e) = result {
                            let mut guard = first_err.lock().unwrap();
                            if guard.is_none() {
                                *guard = Some(e);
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

        dir_dates.apply();
        Ok(true)
    }
}

impl ArchiveReader for TarHandler {
    fn list(&mut self) -> Result<Vec<ArchiveEntry>> {
        let reader = self.open_reader()?;
        let mut archive = tar::Archive::new(reader);

        let mut entries = Vec::new();
        for entry in archive.entries()? {
            let entry = entry?;
            let path_str = entry.path()?.to_string_lossy().to_string();
            let is_dir = entry.header().entry_type().is_dir();
            let size = entry.size();
            let modified = entry
                .header()
                .mtime()
                .ok()
                .and_then(|secs| DateTime::from_timestamp(i64::try_from(secs).ok()?, 0));

            entries.push(ArchiveEntry {
                name: path_str,
                size,
                compressed_size: None,
                is_dir,
                modified,
                crc32: None,
                encrypted: false,
            });
        }

        Ok(entries)
    }

    fn extract(&mut self, options: &ExtractOptions, filter: Option<&EntryFilter>) -> Result<()> {
        let num_threads = options.thread_count();

        if num_threads > 1 && self.try_extract_plain_parallel(options, filter, num_threads)? {
            return Ok(());
        }

        let mut reader = self.open_reader()?;
        if num_threads > 1 && self.format != ArchiveFormat::Tar {
            // Decompress on a separate thread so decoding overlaps with
            // header parsing and file writes.
            reader = Box::new(file_io::ReadAhead::new(reader)?);
        }
        let mut archive = tar::Archive::new(reader);

        fs::create_dir_all(&options.output_dir)?;

        let mut known_dirs: HashSet<PathBuf> = HashSet::new();
        known_dirs.insert(options.output_dir.clone());
        // Files written by this run (target -> where it was written, which
        // differs when renamed): the only valid hard-link sources.
        let mut extracted: HashMap<PathBuf, PathBuf> = HashMap::new();
        let mut dir_dates = file_io::DirDates::default();

        for entry in archive.entries()? {
            let mut entry = entry?;
            let entry_type = entry.header().entry_type();

            // Metadata records, not files (e.g. git's `pax_global_header`).
            if matches!(
                entry_type,
                EntryType::XGlobalHeader | EntryType::XHeader | EntryType::GNULongName | EntryType::GNULongLink
            ) {
                continue;
            }

            let name = entry.path()?.to_string_lossy().to_string();
            if !filter::selected(filter, &name) {
                continue;
            }

            let Some(target_path) = paths::entry_target(&options.output_dir, &name, options.flat)?
            else {
                continue;
            };
            let modified = header_time(entry.header());

            if entry_type.is_dir() {
                if !options.flat {
                    if known_dirs.insert(target_path.clone()) {
                        fs::create_dir_all(&target_path)?;
                    }
                    dir_dates.push(target_path, modified);
                }
                continue;
            }

            match entry_type {
                EntryType::Regular | EntryType::Continuous | EntryType::GNUSparse => {
                    // Existing file: overwrite, skip, rename or ask (OA-9).
                    let Some(write_to) = options.conflicts.resolve(&target_path)? else {
                        continue;
                    };
                    create_parent(&write_to, &mut known_dirs)?;
                    let size = entry.size();
                    file_io::copy_to_file(&mut entry, &write_to, size, modified, options.progress.as_deref())?;
                    extracted.insert(target_path, write_to);
                }
                EntryType::Link => {
                    // A hard link is written as a copy of its target, which
                    // must be a file this run already extracted. No link is
                    // created, so it cannot point anywhere else.
                    let link = entry.link_name()?.map(|link| link.to_string_lossy().to_string());
                    let source = link
                        .as_deref()
                        .and_then(|link| paths::entry_target(&options.output_dir, link, options.flat).ok().flatten())
                        .filter(|source| source != &target_path)
                        .and_then(|source| extracted.get(&source).cloned());
                    match source {
                        Some(source) => {
                            let Some(write_to) = options.conflicts.resolve(&target_path)? else {
                                continue;
                            };
                            create_parent(&write_to, &mut known_dirs)?;
                            let size = fs::metadata(&source)?.len();
                            let mut reader = File::open(&source)?;
                            file_io::copy_to_file(&mut reader, &write_to, size, modified, options.progress.as_deref())?;
                            extracted.insert(target_path, write_to);
                        }
                        None => warn(
                            options,
                            format!(
                                "skipped hard link {name} -> {}: target was not extracted from this archive",
                                link.as_deref().unwrap_or("?")
                            ),
                        ),
                    }
                }
                EntryType::Symlink => {
                    // Never created: a link can redirect later entries outside
                    // the output directory.
                    let link = entry.link_name()?.map(|link| link.to_string_lossy().to_string());
                    warn(
                        options,
                        format!("skipped symbolic link {name} -> {}", link.as_deref().unwrap_or("?")),
                    );
                }
                _ => warn(options, format!("skipped special file {name} ({entry_type:?})")),
            }
        }

        dir_dates.apply();
        Ok(())
    }

    fn test(&mut self, _password: Option<&str>, filter: Option<&EntryFilter>, progress: Option<&Progress>) -> Result<()> {
        let reader = self.open_reader()?;
        let mut archive = tar::Archive::new(reader);

        // Streamed: the total is unknown, so only bytes are reported.
        for entry in archive.entries()? {
            let mut entry = entry?;
            if filter.is_some() {
                let name = entry.path()?.to_string_lossy().into_owned();
                if !filter::selected(filter, &name) {
                    continue; // the tar reader skips unread data itself
                }
            }
            file_io::drain(&mut entry, progress)?;
        }

        Ok(())
    }
}

/// Creates `path`'s parent directory once per directory.
fn create_parent(path: &Path, known_dirs: &mut HashSet<PathBuf>) -> std::io::Result<()> {
    if let Some(parent) = path.parent()
        && !known_dirs.contains(parent)
    {
        fs::create_dir_all(parent)?;
        known_dirs.insert(parent.to_path_buf());
    }
    Ok(())
}

/// Reports an entry that was skipped: to the caller's progress handle when
/// there is one (the GUI shows it), otherwise on stderr (the CLI).
fn warn(options: &ExtractOptions, message: String) {
    match &options.progress {
        Some(progress) => progress.warn(message),
        None => eprintln!("Warning: {message}"),
    }
}

impl ArchiveWriter for TarHandler {
    fn create(archive_path: &Path, files: &[Input], options: &CompressionOptions) -> Result<()> {
        let file = File::create(archive_path)
            .with_context(|| format!("Failed to create archive: {}", archive_path.display()))?;
        let buf_file = BufWriter::with_capacity(file_io::ARCHIVE_BUFFER_SIZE, file);

        let format = ArchiveFormat::from_path(archive_path).unwrap_or(ArchiveFormat::Tar);
        let writer = TarOutput::new(buf_file, format, options)?;

        let mut builder = tar::Builder::new(writer);

        for source in inputs::sources(files)? {
            if source.is_dir {
                append_tar_dir(&mut builder, &source.name, &source.metadata)?;
            } else {
                append_tar_file(&mut builder, &source.name, &source.path)?;
            }
        }

        builder.into_inner()?.finish()?;
        Ok(())
    }
}

type ArchiveFile = BufWriter<File>;

/// Encoder memory allowed across xz workers, as for the 7z writer.
const XZ_MEMORY_BUDGET_KIB: u64 = 1536 * 1024;

/// Workers that fit the memory budget: each holds an encoder plus an input
/// and an output block.
fn xz_worker_count(requested: usize, options: &XzOptions, block_size: u64) -> usize {
    let per_worker_kib = options.lzma_options.get_memory_usage() as u64 + 2 * block_size / 1024;
    let by_memory = (XZ_MEMORY_BUDGET_KIB / per_worker_kib.max(1)).max(1) as usize;
    requested.min(by_memory).clamp(1, 256)
}

/// The byte sink behind `tar::Builder`: the archive file itself, a
/// single-stream encoder, or the block-parallel compressor.
enum TarOutput {
    Plain(ArchiveFile),
    Gzip(GzEncoder<ArchiveFile>),
    Bzip2(BzEncoder<ArchiveFile>),
    Parallel(ParallelCompressor<ArchiveFile>),
    Xz(XzWriter<ArchiveFile>),
    /// xz has its own block-parallel encoder; it writes one standard stream.
    XzMt(XzWriterMt<ArchiveFile>),
}

impl TarOutput {
    fn new(file: ArchiveFile, format: ArchiveFormat, options: &CompressionOptions) -> Result<Self> {
        let codec = match format {
            ArchiveFormat::Tar => return Ok(Self::Plain(file)),
            ArchiveFormat::TarXz => return Self::xz(file, options),
            ArchiveFormat::TarGz => Codec::Gzip(options.level.clamp(0, 9) as u32),
            ArchiveFormat::TarBz2 => Codec::Bzip2(options.level.clamp(1, 9) as u32),
            _ => anyhow::bail!("Invalid tar archive target"),
        };

        let requested = options.thread_count();
        let workers = stream_compress::worker_count(codec, requested);
        if workers > 1 {
            return Ok(Self::Parallel(ParallelCompressor::new(file, codec, workers)?));
        }

        // One thread: a single gzip member / bzip2 stream, exactly as before.
        Ok(match codec {
            Codec::Gzip(level) => Self::Gzip(GzEncoder::new(file, GzCompression::new(level))),
            Codec::Bzip2(level) => Self::Bzip2(BzEncoder::new(file, BzCompression::new(level))),
        })
    }

    /// The xz encoder: block-parallel when more than one worker fits in the
    /// encoder memory budget, single-threaded otherwise.
    fn xz(file: ArchiveFile, options: &CompressionOptions) -> Result<Self> {
        let mut xz_options = XzOptions::with_preset(options.level.min(9) as u32);
        if let Some(dict_size) = options.dict_size {
            xz_options.lzma_options.dict_size = dict_size.clamp(DICT_SIZE_MIN, DICT_SIZE_MAX);
        }

        let requested = options.thread_count();
        // Blocks of 3 × the dictionary, as xz itself uses (at least 1 MiB).
        let block_size = (3 * xz_options.lzma_options.dict_size as u64).max(1024 * 1024);
        let workers = xz_worker_count(requested, &xz_options, block_size);

        if workers > 1 {
            xz_options.set_block_size(NonZeroU64::new(block_size));
            Ok(Self::XzMt(XzWriterMt::new(file, xz_options, workers as u32)?))
        } else {
            Ok(Self::Xz(XzWriter::new(file, xz_options)?))
        }
    }

    /// Write the compressed stream's trailer and flush the archive file.
    /// Dropping an encoder instead would swallow errors from the final write.
    fn finish(self) -> std::io::Result<()> {
        let mut file = match self {
            Self::Plain(file) => file,
            Self::Gzip(enc) => enc.finish()?,
            Self::Bzip2(enc) => enc.finish()?,
            Self::Parallel(enc) => enc.finish()?,
            Self::Xz(enc) => enc.finish()?,
            Self::XzMt(enc) => enc.finish()?,
        };
        file.flush()
    }
}

impl Write for TarOutput {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            Self::Plain(w) => w.write(buf),
            Self::Gzip(w) => w.write(buf),
            Self::Bzip2(w) => w.write(buf),
            Self::Parallel(w) => w.write(buf),
            Self::Xz(w) => w.write(buf),
            Self::XzMt(w) => w.write(buf),
        }
    }

    fn write_all(&mut self, buf: &[u8]) -> std::io::Result<()> {
        match self {
            Self::Plain(w) => w.write_all(buf),
            Self::Gzip(w) => w.write_all(buf),
            Self::Bzip2(w) => w.write_all(buf),
            Self::Parallel(w) => w.write_all(buf),
            Self::Xz(w) => w.write_all(buf),
            Self::XzMt(w) => w.write_all(buf),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            Self::Plain(w) => w.flush(),
            Self::Gzip(w) => w.flush(),
            Self::Bzip2(w) => w.flush(),
            Self::Parallel(w) => w.flush(),
            Self::Xz(w) => w.flush(),
            Self::XzMt(w) => w.flush(),
        }
    }
}

fn append_tar_file<W: Write>(builder: &mut tar::Builder<W>, name: &str, path: &Path) -> Result<()> {
    let file = file_io::open_sequential(path)?;
    // Read metadata from the opened handle so the header size matches the
    // bytes about to be copied, even if the file changed after traversal.
    let metadata = file.metadata()?;

    let mut header = Header::new_gnu();
    header.set_metadata(&metadata);

    if metadata.len() < file_io::SMALL_FILE_THRESHOLD {
        builder.append_data(&mut header, name, file)?;
    } else {
        let mut reader = BufReader::with_capacity(file_io::IO_BUFFER_SIZE, file);
        builder.append_data(&mut header, name, &mut reader)?;
    }

    Ok(())
}

fn append_tar_dir<W: Write>(
    builder: &mut tar::Builder<W>,
    name: &str,
    metadata: &fs::Metadata,
) -> Result<()> {
    let mut header = Header::new_gnu();
    header.set_metadata(metadata);
    header.set_entry_type(tar::EntryType::Directory);
    header.set_size(0);
    builder.append_data(&mut header, name, empty())?;
    Ok(())
}
